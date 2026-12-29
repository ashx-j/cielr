//! The sign-in store: `<cielR home>/auth.json` with each route's registrations, and the
//! separate `auth.lock` that every writer takes.
//!
//! `Store::read` reads without the lock, for a request that only needs the current token.
//! Each writer reads again under `auth.lock`. A refresh polls for that lock so it can stop
//! waiting without blocking a worker. A lock on `auth.json` itself would protect nothing,
//! because the write replaces the file by a rename.
//!
//! Every function here does blocking file work, and `Store::lock` waits for other processes.
//! Callers on the runtime run them with `spawn_blocking`.

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::limits;
use crate::session::{ignore_missing, private_dir, private_file, sync_dir};

/// `auth.json` as cielR reads and writes it.
#[derive(Serialize, Deserialize, Default, Debug, Clone, PartialEq)]
pub struct AuthFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chatgpt: Option<ChatGptRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub openai: Option<KeyEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic: Option<KeyEntry>,
    /// Routes this version does not handle, kept as they were.
    #[serde(flatten)]
    pub other: Map<String, Value>,
}

/// A key route.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct KeyEntry {
    pub key: Secret,
}

/// The ChatGPT route: this machine's host id and every account signed in on it.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct ChatGptRoute {
    /// `urn:uuid:<uuid v4>`, made and saved before the first sign-in, one per machine. An
    /// identifier, not a secret.
    pub host_id: String,
    /// The `id` of the registration new threads use.
    #[serde(default)]
    pub current: Option<u32>,
    #[serde(default)]
    pub registrations: Vec<Registration>,
}

impl ChatGptRoute {
    pub fn registration(&self, id: u32) -> Option<&Registration> {
        self.registrations.iter().find(|r| r.id == id)
    }

    pub fn registration_mut(&mut self, id: u32) -> Option<&mut Registration> {
        self.registrations.iter_mut().find(|r| r.id == id)
    }
}

/// One account signed in on this machine. A thread records the `id` it was made under and
/// keeps using that registration while it is signed in.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Registration {
    /// cielR's own number for it, shown by `cielr login chatgpt --list` and never reused.
    pub id: u32,
    /// The client id OpenAI issued at this registration's first sign-in on this machine,
    /// bound to one user and one workspace. Sign-ins find their registration by it.
    pub client_id: String,
    /// The ID token's `sub`.
    pub subject: String,
    /// The ID token's `email`, which names the account in messages.
    #[serde(default)]
    pub email: Option<String>,
    /// The last validated ID token, sent as `id_token_hint` when this account signs in again.
    /// A sign-out clears it, a refresh that finds the sign-in gone keeps it.
    #[serde(default)]
    pub id_token: Option<Secret>,
    /// `None` once the account is signed out.
    #[serde(default)]
    pub tokens: Option<Tokens>,
    /// The scopes OpenAI granted, from the last token answer.
    #[serde(default)]
    pub scopes: Vec<String>,
}

impl Registration {
    /// The account's name for messages: its email, else its number.
    pub fn account(&self) -> String {
        match &self.email {
            Some(email) => email.clone(),
            None => format!("account {}", self.id),
        }
    }
}

/// A registration's tokens. Times are Unix seconds.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Tokens {
    pub access_token: Secret,
    #[serde(default)]
    pub refresh_token: Option<Secret>,
    pub expires_at: u64,
    /// No refresh before this time, from the token answer's `earliest_refresh_at`.
    #[serde(default)]
    pub earliest_refresh_at: Option<u64>,
}

/// A token or other secret. Its `Debug` prints nothing of it, so a token never reaches a log
/// line or a test failure through a struct that holds it.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("Secret(..)")
    }
}

/// Where the sign-ins of one cielR home live.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The store in `home`, normally `identity::home()`.
    pub fn new(home: &Path) -> Self {
        Self {
            dir: home.to_owned(),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.dir.join("auth.json")
    }

    fn temp(&self) -> PathBuf {
        self.dir.join("auth.json.tmp")
    }

    /// Reads `auth.json` without the lock. A missing file is an empty store.
    pub fn read(&self) -> io::Result<AuthFile> {
        self.read_bytes().map(|(file, _)| file)
    }

    fn read_bytes(&self) -> io::Result<(AuthFile, Vec<u8>)> {
        let path = self.path();
        // A new sign-in is a new file, so this one keeps its length and needs no read that finds its end.
        let read = |file: File| {
            let length = file.metadata()?.len();
            let mut bytes = Vec::with_capacity(length as usize);
            // Some file systems give 0 for a length they do not know.
            let most = if length == 0 { u64::MAX } else { length };
            file.take(most).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        let bytes = match File::open(&path).and_then(read) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
            Err(error) => return Err(error),
        };
        // Only the place: serde_json's message can quote a value it read, such as a token.
        let file = serde_json::from_slice(&bytes).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is not a valid sign-in file (line {}, column {})",
                    path.display(),
                    error.line(),
                    error.column()
                ),
            )
        })?;
        Ok((file, bytes))
    }

    /// Takes `auth.lock`, waiting for any other process that holds it. The lock ends when
    /// the returned `Locked` drops. Makes the folder, and sets mode 0700 on one that exists.
    pub fn lock(&self) -> io::Result<Locked> {
        let file = self.lock_file()?;
        file.lock()?;
        self.locked(file)
    }

    pub(super) fn lock_file(&self) -> io::Result<File> {
        private_dir(&self.dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if fs::metadata(&self.dir)?.permissions().mode() & 0o777 != 0o700 {
                fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
            }
        }
        private_file()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.dir.join("auth.lock"))
    }

    /// The caller already holds the exclusive lock on `file`.
    pub(super) fn for_refresh(&self, file: File) -> io::Result<(Locked, AuthFile, [u8; 32])> {
        let locked = self.locked(file)?;
        let (file, bytes) = self.read_bytes()?;
        Ok((locked, file, checksum(&bytes)))
    }

    fn locked(&self, mut file: File) -> io::Result<Locked> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let note = serde_json::from_slice(&bytes).ok();
        let mut locked = Locked {
            store: self.clone(),
            lock: file,
            note,
        };
        locked.recover()?;
        Ok(locked)
    }
}

#[derive(Serialize, Deserialize)]
enum Note {
    Rotation {
        before: [u8; 32],
        after: [u8; 32],
    },
    InvalidClient {
        registration: [u8; 32],
        finished: SystemTime,
        detail: String,
    },
}

fn checksum(bytes: &[u8]) -> [u8; 32] {
    digest(&SHA256, bytes).as_ref().try_into().expect("SHA256")
}

/// The store while this handle holds its lock.
pub struct Locked {
    store: Store,
    lock: File,
    note: Option<Note>,
}

impl Locked {
    fn record(&mut self, note: Note) -> io::Result<()> {
        self.lock.rewind()?;
        self.lock.set_len(0)?;
        self.lock.write_all(&serde_json::to_vec(&note)?)?;
        Ok(())
    }

    // Only the exact replacement of this version of auth.json may survive a failed rename.
    fn recover(&mut self) -> io::Result<()> {
        let temp = self.store.temp();
        if let Some(Note::Rotation { before, after }) = self.note {
            let path = self.store.path();
            if temp.try_exists()?
                && path.try_exists()?
                && checksum(&fs::read(&path)?) == before
                && checksum(&fs::read(&temp)?) == after
            {
                rename_retrying(&temp, &path)?;
                sync_dir(&self.store.dir)?;
            }
            self.lock.set_len(0)?;
        }
        ignore_missing(fs::remove_file(temp))
    }

    // An independent attempt may try again even when the saved registration is identical.
    pub(super) fn rejection(
        &self,
        registration: &Registration,
        started: SystemTime,
    ) -> Option<&str> {
        if let Some(Note::InvalidClient {
            registration: prior,
            finished,
            detail,
        }) = &self.note
            && started < *finished
            && *finished <= SystemTime::now()
            && *prior == checksum(&serde_json::to_vec(registration).ok()?)
        {
            return Some(detail);
        }
        None
    }

    pub(super) fn reject(&mut self, registration: &Registration, detail: String) -> io::Result<()> {
        self.record(Note::InvalidClient {
            registration: checksum(&serde_json::to_vec(registration)?),
            finished: SystemTime::now(),
            detail,
        })
    }

    /// Reads `auth.json` again, now that no other writer can change it.
    pub fn read(&self) -> io::Result<AuthFile> {
        self.store.read()
    }

    /// Replaces `auth.json`: a new temp file with mode 0600, flushed to disk, then renamed
    /// into place. The fixed temp name is safe because only the lock holder writes, and `lock`
    /// removed one a crash left behind, so its mode never reaches `auth.json`.
    pub fn write(&self, file: &AuthFile) -> io::Result<()> {
        self.stage(&serde_json::to_vec_pretty(file)?)?;
        self.publish()
    }

    pub(super) fn rotate(mut self, before: [u8; 32], file: &AuthFile) -> io::Result<()> {
        let json = serde_json::to_vec_pretty(file)?;
        self.record(Note::Rotation {
            before,
            after: checksum(&json),
        })?;
        self.lock.sync_all()?;
        self.stage(&json)?;
        self.publish()?;
        self.lock.set_len(0)
    }

    fn stage(&self, json: &[u8]) -> io::Result<()> {
        let temp = self.store.temp();
        let mut out = private_file().write(true).create_new(true).open(&temp)?;
        out.write_all(json)?;
        out.sync_all()
    }

    fn publish(&self) -> io::Result<()> {
        rename_retrying(&self.store.temp(), &self.store.path())?;
        sync_dir(&self.store.dir)
    }
}

/// Renames `from` over `to`. On Windows the rename fails while another process, such as a virus
/// scanner, has either file open, so a refused rename is tried again for up to
/// `AUTH_RENAME_RETRY`.
pub(crate) fn rename_retrying(from: &Path, to: &Path) -> io::Result<()> {
    /// Windows' ERROR_SHARING_VIOLATION, which std gives no kind. It is about `from`.
    const IN_USE: i32 = 32;
    let give_up = Instant::now() + limits::AUTH_RENAME_RETRY;
    let refused = |error: &io::Error| {
        error.kind() == io::ErrorKind::PermissionDenied
            || (cfg!(windows) && error.raw_os_error() == Some(IN_USE))
    };
    loop {
        match fs::rename(from, to) {
            Err(error) if refused(&error) && Instant::now() < give_up => {
                std::thread::sleep(Duration::from_millis(20));
            }
            other => return other,
        }
    }
}
