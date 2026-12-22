//! Instruction files: the user's global file, and the project's files from the repository root
//! down to the cwd. Every function here reads files and blocks.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read};
use std::path::{Path, PathBuf};

use crate::identity;
use crate::limits::{INSTRUCTION_FILE_MAX_BYTES, INSTRUCTION_FILES_MAX_BYTES};
use crate::mcp::warn;
use crate::tools::Private;

/// A folder's instruction file names, the winner first.
const FILE_NAMES: [&str; 2] = ["AGENTS.md", "CLAUDE.md"];

/// The folders the global instruction file is looked up in. `Homes::detect` finds the real
/// ones, and tests build their own so they never read the real home folder.
#[derive(Clone, Debug)]
pub struct Homes {
    /// cielR's folder (`identity::home`), which holds the global `AGENTS.md`.
    pub cielr: PathBuf,
    /// The user's home folder, which holds `.claude/CLAUDE.md`. `None` when the system has none.
    pub user: Option<PathBuf>,
}

impl Homes {
    /// The real folders: `CIELR_HOME` or `~/.cielr`, and the user's home folder.
    pub fn detect() -> io::Result<Homes> {
        Ok(Homes {
            cielr: identity::home()?,
            user: std::env::home_dir(),
        })
    }

    /// cielR's own global file.
    fn own_file(&self) -> PathBuf {
        real(&self.cielr).join("AGENTS.md")
    }

    /// The paths no instruction file is read from. It resolves them, for `global` and `project`.
    pub fn private(&self) -> Private {
        Private::of_instructions(&self.own_file())
    }
}

/// One instruction file as read. `cut` says why `text` holds only the file's start.
#[derive(Debug)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub text: String,
    pub cut: Option<Cut>,
}

/// Why an instruction file's text was cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cut {
    /// The file is longer than `INSTRUCTION_FILE_MAX_BYTES`.
    File,
    /// The files before it and its own text pass `INSTRUCTION_FILES_MAX_BYTES`. Its text may
    /// be empty.
    Total,
}

/// The global file: `<cielR home>/AGENTS.md`, or `~/.claude/CLAUDE.md` when that one is missing.
pub fn global(homes: &Homes, private: &Private) -> Option<InstructionFile> {
    let mut candidates = vec![homes.own_file()];
    if let Some(user) = &homes.user {
        candidates.push(real(user).join(".claude").join("CLAUDE.md"));
    }
    first_present(candidates, private)
}

/// The project's files, outermost first: one per folder from the repository root down to
/// `cwd`, `AGENTS.md` before `CLAUDE.md` in the same folder. Outside a repository only `cwd`
/// itself is read, so a thread in a loose folder never picks up files from the folders above.
/// The walk follows `cwd` with its symlinks resolved, so the paths are the real ones.
pub fn project(cwd: &Path, private: &Private) -> Vec<InstructionFile> {
    let cwd = real(cwd);
    let folders: Vec<&Path> = match repo_root(&cwd) {
        Some(root) => {
            let below_root = cwd.ancestors().take_while(|folder| *folder != root);
            below_root.chain([root]).collect()
        }
        None => vec![&cwd],
    };
    folders
        .into_iter()
        .rev()
        .filter_map(|folder| first_present(FILE_NAMES.map(|name| folder.join(name)), private))
        .collect()
}

/// Cuts the files, in prompt order, so their texts together stay within
/// `INSTRUCTION_FILES_MAX_BYTES`. A file past the total keeps its tag and path with no text, so
/// the model can still read it.
pub fn cap_total<'f>(files: impl IntoIterator<Item = &'f mut InstructionFile>) {
    let mut left = INSTRUCTION_FILES_MAX_BYTES;
    for file in files {
        if file.text.len() > left {
            file.text.truncate(file.text.floor_char_boundary(left));
            file.cut = Some(Cut::Total);
        }
        left -= file.text.len();
    }
}

/// The nearest folder at or above `cwd` that holds a `.git` folder or file. A worktree or a
/// submodule has a `.git` file, so it is its own root. Pass a path from `real`.
pub(super) fn repo_root(cwd: &Path) -> Option<&Path> {
    cwd.ancestors()
        .find(|folder| folder.join(".git").symlink_metadata().is_ok())
}

/// `path` with its symlinks resolved, so a walk up from it sees the real folders above. A path
/// that cannot be resolved comes back as given.
pub(super) fn real(path: &Path) -> PathBuf {
    match path.canonicalize() {
        Ok(real) if cfg!(windows) => without_verbatim_prefix(real),
        Ok(real) => real,
        Err(_) => path.to_owned(),
    }
}

/// Windows writes a resolved path as `\\?\C:\x` or `\\?\UNC\host\share\x`. The prompt and the
/// permission titles show `C:\x` and `\\host\share\x`, as the user writes them. Any other path comes
/// back unchanged, and so does one with a name that ends in a dot or a space: without the prefix
/// Windows drops that character and means another file.
pub(crate) fn without_verbatim_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if text.split('\\').any(|name| name.ends_with(['.', ' '])) {
        return path;
    }
    if let Some(share) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{share}"));
    }
    match text.strip_prefix(r"\\?\") {
        Some(drive) if drive.as_bytes().get(1) == Some(&b':') => PathBuf::from(drive),
        _ => path,
    }
}

/// The first of `candidates` that exists. Only a missing file lets the next one be tried. A
/// file that exists wins even when it is empty, private or cannot be read, and then gives `None`,
/// so an empty `AGENTS.md` hides its folder's `CLAUDE.md`.
fn first_present(
    candidates: impl IntoIterator<Item = PathBuf>,
    private: &Private,
) -> Option<InstructionFile> {
    for path in candidates {
        match read(&path, private) {
            Ok(file) if file.text.is_empty() => return None,
            Ok(file) => return Some(file),
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Reads one instruction file, at most `INSTRUCTION_FILE_MAX_BYTES` of it, without a leading
/// BOM and trailing whitespace. A path that is not a file, or is private, is an error other than
/// `NotFound`. A repository can hold a link to a private file, and the user gets a warning.
fn read(path: &Path, private: &Private) -> io::Result<InstructionFile> {
    fs::metadata(path)?;
    if private.denies(path) {
        warn(&format!(
            "leaving out {}: it leads to private data of cielR, a sign-in or a process",
            path.display()
        ));
        return Err(io::Error::other("private"));
    }
    let (text, cut) = read_start(path, INSTRUCTION_FILE_MAX_BYTES)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).trim_end();
    Ok(InstructionFile {
        path: path.to_owned(),
        text: text.to_owned(),
        cut: cut.then_some(Cut::File),
    })
}

/// Reads at most `limit` bytes from the start of the file at `path`, as text, and whether the
/// file is longer. A path that is not a file is an error other than `NotFound`. The check comes
/// before the open, because opening a FIFO waits for a writer that may never come.
pub(super) fn read_start(path: &Path, limit: usize) -> io::Result<(String, bool)> {
    if !fs::metadata(path)?.is_file() {
        return Err(io::Error::other("not a file"));
    }
    let file = File::open(path)?;
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    let cut = bytes.len() > limit;
    if cut {
        bytes.truncate(limit);
        // Drop a character the cut split, rather than show a replacement character.
        if let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            bytes.truncate(error.valid_up_to());
        }
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), cut))
}
