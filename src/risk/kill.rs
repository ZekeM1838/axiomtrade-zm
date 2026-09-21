//! Kill switch: two sentinel files.
//!
//! - `KILL_SWITCH_PATH` present: **halt**. No new entries; open positions
//!   keep being managed by every rail and exit rule.
//! - `KILL_FLATTEN_PATH` present: **flatten**. Exit everything at market,
//!   then halt. Wins over plain halt when both exist.
//!
//! Files rather than signals so the switch survives a crashed process: a
//! restart finds the sentinel and stays halted. The attribution breaker trips
//! by writing the halt sentinel for the same reason.
//!
//! The file's contents are a human-readable reason. Presence is what counts;
//! an empty file halts exactly as hard as one with a reason in it.

use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum KillState {
    Run,
    /// Stop entering, keep managing open positions.
    Halt,
    /// Exit every position at market, then halt.
    Flatten,
}

impl KillState {
    pub fn blocks_entries(&self) -> bool {
        !matches!(self, KillState::Run)
    }
}

#[derive(Debug, Clone)]
pub struct KillSwitch {
    pub halt_path: PathBuf,
    pub flatten_path: PathBuf,
}

impl KillSwitch {
    pub fn new(halt_path: impl Into<PathBuf>, flatten_path: impl Into<PathBuf>) -> Self {
        Self { halt_path: halt_path.into(), flatten_path: flatten_path.into() }
    }

    /// Paths from `KILL_SWITCH_PATH` / `KILL_FLATTEN_PATH`, defaulting to the
    /// values in `.env.example`.
    pub fn from_env() -> Self {
        let get = |k: &str, d: &str| {
            std::env::var(k).ok().filter(|v| !v.trim().is_empty()).unwrap_or_else(|| d.into())
        };
        Self::new(get("KILL_SWITCH_PATH", "./data/KILL"), get("KILL_FLATTEN_PATH", "./data/KILL_FLATTEN"))
    }

    /// Current state. Checked before every entry and on every loop tick.
    ///
    /// **Fails closed.** If the filesystem cannot answer whether a sentinel
    /// exists (permissions, a vanished mount), the answer is `Halt` — or
    /// `Flatten` if that is the path that errored. A switch that reads
    /// "run" whenever it cannot see is not a switch.
    pub fn state(&self) -> KillState {
        match sentinel_present(&self.flatten_path) {
            Present::Yes | Present::Unknown => return KillState::Flatten,
            Present::No => {}
        }
        match sentinel_present(&self.halt_path) {
            Present::Yes | Present::Unknown => KillState::Halt,
            Present::No => KillState::Run,
        }
    }

    /// Write the halt sentinel with a reason. Used by the operator (`trader
    /// kill`) and by the attribution breaker.
    pub fn engage_halt(&self, reason: &str, now_ms: i64) -> io::Result<()> {
        write_sentinel(&self.halt_path, reason, now_ms)
    }

    pub fn engage_flatten(&self, reason: &str, now_ms: i64) -> io::Result<()> {
        write_sentinel(&self.flatten_path, reason, now_ms)
    }

    /// Remove both sentinels. An absent file is not an error.
    pub fn clear(&self) -> io::Result<()> {
        for p in [&self.flatten_path, &self.halt_path] {
            match std::fs::remove_file(p) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// The reason text of whichever sentinel is in force, for display.
    pub fn reason(&self) -> Option<String> {
        let path = match self.state() {
            KillState::Run => return None,
            KillState::Flatten => &self.flatten_path,
            KillState::Halt => &self.halt_path,
        };
        Some(std::fs::read_to_string(path).unwrap_or_else(|e| format!("<unreadable: {e}>")))
    }
}

enum Present {
    Yes,
    No,
    Unknown,
}

fn sentinel_present(path: &Path) -> Present {
    match path.try_exists() {
        Ok(true) => Present::Yes,
        Ok(false) => Present::No,
        Err(_) => Present::Unknown,
    }
}

fn write_sentinel(path: &Path, reason: &str, now_ms: i64) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    std::fs::write(path, format!("{reason}\nengaged_at_ms={now_ms}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn switch() -> (KillSwitch, PathBuf) {
        let dir = std::env::temp_dir().join(format!("kill-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        (KillSwitch::new(dir.join("KILL"), dir.join("KILL_FLATTEN")), dir)
    }

    #[test]
    fn no_sentinel_means_run() {
        let (k, _d) = switch();
        assert_eq!(k.state(), KillState::Run);
        assert!(!k.state().blocks_entries());
        assert_eq!(k.reason(), None);
    }

    #[test]
    fn halt_sentinel_blocks_entries_and_carries_its_reason() {
        let (k, _d) = switch();
        k.engage_halt("operator: lunch", 1).unwrap();
        assert_eq!(k.state(), KillState::Halt);
        assert!(k.state().blocks_entries());
        assert!(k.reason().unwrap().starts_with("operator: lunch"));
    }

    #[test]
    fn flatten_wins_over_halt() {
        let (k, _d) = switch();
        k.engage_halt("halt", 1).unwrap();
        k.engage_flatten("get out", 2).unwrap();
        assert_eq!(k.state(), KillState::Flatten);
        assert!(k.reason().unwrap().starts_with("get out"));
    }

    #[test]
    fn an_empty_sentinel_halts_as_hard_as_a_written_one() {
        let (k, _d) = switch();
        std::fs::write(&k.halt_path, "").unwrap();
        assert_eq!(k.state(), KillState::Halt);
    }

    #[test]
    fn clear_removes_both_and_tolerates_absence() {
        let (k, _d) = switch();
        k.clear().unwrap(); // nothing there: not an error
        k.engage_halt("a", 1).unwrap();
        k.engage_flatten("b", 1).unwrap();
        k.clear().unwrap();
        assert_eq!(k.state(), KillState::Run);
    }

    #[test]
    fn engage_creates_the_directory() {
        let dir = std::env::temp_dir().join(format!("kill-{}", uuid::Uuid::new_v4())).join("nested");
        let k = KillSwitch::new(dir.join("KILL"), dir.join("KILL_FLATTEN"));
        k.engage_halt("breaker", 1).unwrap();
        assert_eq!(k.state(), KillState::Halt);
    }

    /// A sentinel whose existence cannot be determined must read as engaged.
    /// A directory without search permission makes `try_exists` error.
    #[cfg(unix)]
    #[test]
    fn unreadable_sentinel_location_fails_closed() {
        use std::os::unix::fs::PermissionsExt;
        let (k, dir) = switch();
        let locked = dir.join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        let k = KillSwitch::new(locked.join("KILL"), k.flatten_path.clone());
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();

        // Root ignores permission bits, so only assert when the lock bit.
        let permission_bit = std::fs::read_dir(&locked).is_err();
        let state = k.state();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();

        if permission_bit {
            assert_eq!(state, KillState::Halt, "unknown must fail closed");
        }
    }
}
