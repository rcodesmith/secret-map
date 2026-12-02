//! What `push` last sent to each destination. Some destinations can't be read
//! back (GitHub secrets, for one), so a salted digest of each pushed value is
//! kept in `.git/secretmap/push-state.toml` and unchanged values are skipped.
//!
//! `pull` records the text files it wrote the same way, in `pull-state.toml`,
//! to recognise them later: unlike env files, they carry no header. It's a
//! separate file because older versions would drop keys they don't know.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::repo;

/// The on-disk form of `push-state.toml` and `pull-state.toml`.
#[derive(Serialize, Deserialize)]
struct StateFile {
    /// Random, per clone, hex-encoded; stops digests being matched against
    /// guessed values or compared across clones.
    salt: String,
    /// State key -> digest of the value last pushed there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pushed: BTreeMap<String, String>,
    /// Path in the repository -> digest of the text file last written there.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    written: BTreeMap<String, String>,
}

/// The push or pull state of this clone, loaded from (and saved to) the git directory.
pub struct State {
    path: PathBuf,
    file: StateFile,
}

impl State {
    /// Load the push state from `git_dir`, or start an empty one.
    pub fn load(git_dir: &Path) -> Result<State> {
        State::load_file(git_dir, "push-state.toml")
    }

    /// Load the pull state from `git_dir`, or start an empty one.
    pub fn load_pull(git_dir: &Path) -> Result<State> {
        State::load_file(git_dir, "pull-state.toml")
    }

    /// Load the state file called `name`, or start an empty one with a new salt.
    fn load_file(git_dir: &Path, name: &str) -> Result<State> {
        let path = git_dir.join("secretmap").join(name);
        let file = if path.exists() {
            let damaged = |doing| {
                let path = path.display();
                format!("{doing} {path} (if it's damaged, delete it and use --force once)")
            };
            let text = fs::read_to_string(&path).with_context(|| damaged("reading"))?;
            toml::from_str(&text).with_context(|| damaged("parsing"))?
        } else {
            let mut salt = [0u8; 32];
            getrandom::getrandom(&mut salt).context("generating a salt")?;
            StateFile {
                salt: hex(&salt),
                pushed: BTreeMap::new(),
                written: BTreeMap::new(),
            }
        };
        Ok(State { path, file })
    }

    /// Salted SHA-256 of `value`, hex-encoded.
    pub fn digest(&self, value: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.file.salt.as_bytes());
        hasher.update(value);
        hex(&hasher.finalize())
    }

    /// The digest last recorded for `key`, if any.
    pub fn last_pushed(&self, key: &str) -> Option<&str> {
        self.file.pushed.get(key).map(String::as_str)
    }

    /// Note that `digest` was pushed to `key`. Takes effect on disk at `save`.
    pub fn record(&mut self, key: String, digest: String) {
        self.file.pushed.insert(key, digest);
    }

    /// The digest of the text file last written at `rel`, if any.
    pub fn last_written(&self, rel: &Path) -> Option<&str> {
        self.file.written.get(&path_key(rel)).map(String::as_str)
    }

    /// Note that a text file with `digest` was written at `rel`. Takes effect
    /// on disk at `save`.
    pub fn record_written(&mut self, rel: &Path, digest: String) {
        self.file.written.insert(path_key(rel), digest);
    }

    /// Write the state, readable only by the owner.
    pub fn save(&self) -> Result<()> {
        let text = toml::to_string(&self.file).context("serialising state")?;
        repo::write_private(&self.path, text.as_bytes())
    }
}

/// `rel` as a state key, the same however the map spells it (`./x` or `x`).
fn path_key(rel: &Path) -> String {
    let rel: PathBuf = rel
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    rel.display().to_string()
}

/// Lowercase hex encoding.
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::load(dir.path()).unwrap();
        let digest = state.digest(b"value");
        assert_eq!(digest.len(), 64);
        assert_ne!(digest, state.digest(b"other"));
        state.record("github:o/r#env/PRODUCTION/X".into(), digest.clone());
        state.save().unwrap();

        let again = State::load(dir.path()).unwrap();
        assert_eq!(
            again.last_pushed("github:o/r#env/PRODUCTION/X"),
            Some(digest.as_str())
        );
        assert_eq!(again.digest(b"value"), digest);
    }

    #[test]
    fn existing_push_state_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("secretmap")).unwrap();
        fs::write(
            dir.path().join("secretmap/push-state.toml"),
            "salt = \"00\"\n\n[pushed]\n\"github:o/r#repo/X\" = \"abc\"\n",
        )
        .unwrap();
        let state = State::load(dir.path()).unwrap();
        assert_eq!(state.last_pushed("github:o/r#repo/X"), Some("abc"));
    }

    #[test]
    fn written_files_are_kept_apart_from_pushes() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = State::load_pull(dir.path()).unwrap();
        state.record_written(Path::new("./a/b"), "abc".into());
        state.save().unwrap();
        assert!(!dir.path().join("secretmap/push-state.toml").exists());
        let again = State::load_pull(dir.path()).unwrap();
        assert_eq!(again.last_written(Path::new("a/b")), Some("abc"));
        assert_eq!(again.last_written(Path::new("b")), None);
    }
}
