//! Instruction files: the user's global file, and the project's files from the repository root
//! down to the cwd. Every function here reads files and blocks.

use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::identity;
use crate::limits::INSTRUCTION_FILE_MAX_BYTES;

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
}

/// One instruction file as read. `cut` is set when it was longer than
/// `INSTRUCTION_FILE_MAX_BYTES` and `text` holds only its start.
#[derive(Debug)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub text: String,
    pub cut: bool,
}

/// The global file: `<cielR home>/AGENTS.md`, or `~/.claude/CLAUDE.md` when that one is missing.
pub fn global(homes: &Homes) -> Option<InstructionFile> {
    read(&homes.cielr.join("AGENTS.md")).or_else(|| {
        let user = homes.user.as_ref()?;
        read(&user.join(".claude").join("CLAUDE.md"))
    })
}

/// The project's files, outermost first: one per folder from the repository root down to
/// `cwd`, `AGENTS.md` before `CLAUDE.md` in the same folder. Outside a repository only `cwd`
/// itself is read, so a thread in a loose folder never picks up files from the folders above.
pub fn project(cwd: &Path) -> Vec<InstructionFile> {
    let folders: Vec<&Path> = match repo_root(cwd) {
        Some(root) => {
            let below_root = cwd.ancestors().take_while(|folder| *folder != root);
            below_root.chain([root]).collect()
        }
        None => vec![cwd],
    };
    folders
        .into_iter()
        .rev()
        .filter_map(|folder| FILE_NAMES.iter().find_map(|name| read(&folder.join(name))))
        .collect()
}

/// The nearest folder at or above `cwd` that holds a `.git` folder or file. A worktree or a
/// submodule has a `.git` file, so it is its own root.
pub(super) fn repo_root(cwd: &Path) -> Option<&Path> {
    cwd.ancestors()
        .find(|folder| folder.join(".git").symlink_metadata().is_ok())
}

/// Reads one instruction file, at most `INSTRUCTION_FILE_MAX_BYTES` of it, without a leading
/// BOM and trailing whitespace. A path that is missing, not a file or unreadable gives `None`,
/// so the next candidate is tried.
fn read(path: &Path) -> Option<InstructionFile> {
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    let limit = INSTRUCTION_FILE_MAX_BYTES as u64;
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    let cut = bytes.len() as u64 > limit;
    if cut {
        bytes.truncate(INSTRUCTION_FILE_MAX_BYTES);
        // Drop a character the cut split, rather than show a replacement character.
        if let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            bytes.truncate(error.valid_up_to());
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text).trim_end();
    Some(InstructionFile {
        path: path.to_owned(),
        text: text.to_owned(),
        cut,
    })
}
