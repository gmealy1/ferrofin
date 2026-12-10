//! The built-in password-reset provider: a PIN file in the program data
//! directory.
//!
//! Port of `Jellyfin.Server.Implementations.Users.DefaultPasswordResetProvider`.
//! A forgotten-password request from the local network for an account that
//! exists writes `passwordreset<md5>.json` (the entered name's
//! invariant-uppercase UTF-16 MD5) holding a PIN valid for 30 minutes. Every
//! caller gets the same `PinCode` answer and file path, so the answer does not
//! tell which accounts exist. Redeeming the PIN sets the account's password to
//! the PIN as entered and removes the file.
//!
//! The provider borrows the user manager it belongs to, which looks the
//! account up and saves the password, so the two never hold each other.

use std::path::{Path, PathBuf};

use async_trait::async_trait;
use ferrofin_db::entities::users::UserEntity;
use ferrofin_model::users::{ForgotPasswordAction, ForgotPasswordResult, PinRedeemResult};
use ferrofin_traits::error::ServiceError;
use ferrofin_traits::library::UserManager;
use ferrofin_traits::security::PasswordResetManager;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::user_manager::{DEFAULT_PASSWORD_RESET_PROVIDER_ID, FerrofinUserManager};

/// The built-in provider's display name (C# `Name`).
pub const DEFAULT_PASSWORD_RESET_PROVIDER_NAME: &str = "Default Password Reset Provider";

/// Filename prefix for a pending password-reset record under the data dir
/// (`passwordreset<md5>.json`). Port of C#
/// `DefaultPasswordResetProvider._passwordResetFileBase`.
const PASSWORD_RESET_PREFIX: &str = "passwordreset";

/// How long an issued forgot-password pin stays valid. Port of C#
/// `DefaultPasswordResetProvider` (30 minutes).
const PIN_TTL_MINUTES: i64 = 30;

/// How many wrong PINs the server accepts, across all callers, before it
/// deletes every outstanding PIN file. A success resets the count, and the
/// count expires one PIN lifetime after its first miss.
pub const MAX_FAILED_REDEMPTIONS: u32 = 5;

/// The on-disk record of an in-progress forgot-password reset.
///
/// Port of C# `DefaultPasswordResetProvider.SerializablePasswordReset`, written
/// to the program-data directory when a pin is issued and consumed by
/// the `/Pin` redemption.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct SerializablePasswordReset {
    /// When the pin expires.
    expiration_date: chrono::DateTime<chrono::Utc>,
    /// The issued pin (dash-grouped uppercase hex, e.g. `1A-2B-3C-4D`).
    pin: String,
    /// The absolute path of this record (echoed to the client as `PinFile`).
    pin_file: String,
    /// The username this reset belongs to.
    user_name: String,
}

/// Generates a fresh reset pin from 4 random bytes, formatted like C#'s
/// `BitConverter.ToString` (`1A-2B-3C-4D`).
///
/// ponytail: seeds from a v4 UUID's random bytes instead of pulling in a
/// dedicated RNG crate — 32 bits of entropy over a 30-minute window is ample for
/// a single-use, admin-visible reset pin.
fn generate_reset_pin() -> String {
    let b = Uuid::new_v4().into_bytes();
    format!("{:02X}-{:02X}-{:02X}-{:02X}", b[0], b[1], b[2], b[3])
}

/// Comparison ignores grouping dashes, but preserves case (C# Ordinal).
fn normalize_pin(pin: &str) -> String {
    pin.replace('-', "")
}

/// Compares two PINs without stopping at the first differing byte. Only the
/// lengths may leak, and they are fixed by the PIN format.
fn pins_equal(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

/// Wrong PINs counted while a PIN is pending, with when the first was counted.
#[derive(Debug, Default)]
pub(crate) struct FailureWindow {
    count: u32,
    started: Option<chrono::DateTime<chrono::Utc>>,
}

impl FailureWindow {
    /// Counts one wrong PIN at `now`, first dropping a count older than a PIN
    /// lifetime. Returns true when the count has reached `cap`.
    fn record_miss(&mut self, now: chrono::DateTime<chrono::Utc>, cap: u32) -> bool {
        if self
            .started
            .is_some_and(|s| now - s >= chrono::Duration::minutes(PIN_TTL_MINUTES))
        {
            *self = Self::default();
        }
        self.started.get_or_insert(now);
        self.count += 1;
        self.count >= cap
    }

    /// Whether the count is at `cap` at `now`, after dropping an old count.
    fn is_capped(&mut self, now: chrono::DateTime<chrono::Utc>, cap: u32) -> bool {
        if self
            .started
            .is_some_and(|s| now - s >= chrono::Duration::minutes(PIN_TTL_MINUTES))
        {
            self.reset();
        }
        self.count >= cap
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Decides whether a redemption that `matched` a PIN may go ahead. While the
/// window is at the cap (a purge failed) a match is answered like a miss and
/// its file stays until a purge succeeds or the window expires. A miss while a
/// live PIN is pending is counted through [`on_miss`].
fn admit(
    window: &mut FailureWindow,
    now: chrono::DateTime<chrono::Utc>,
    cap: u32,
    matched: bool,
    live: bool,
    purge: impl FnOnce() -> Result<(), ServiceError>,
) -> bool {
    if matched && !window.is_capped(now, cap) {
        window.reset();
        return true;
    }
    if live {
        on_miss(window, now, cap, purge);
    }
    false
}

/// Handles a wrong PIN while a live PIN is pending: counts it and, at the cap,
/// runs `purge`. The count restarts only when the purge succeeded, so a later
/// miss retries it; a failed purge is logged and never changes the answer.
fn on_miss(
    window: &mut FailureWindow,
    now: chrono::DateTime<chrono::Utc>,
    cap: u32,
    purge: impl FnOnce() -> Result<(), ServiceError>,
) {
    if window.record_miss(now, cap) {
        match purge() {
            Ok(()) => window.reset(),
            Err(error) => tracing::warn!(%error, "could not remove the reset PIN files"),
        }
    }
}

/// Deletes every PIN file in `data_dir`.
fn purge_reset_pins(data_dir: &Path) -> Result<(), ServiceError> {
    purge_with(data_dir, |path: &Path| std::fs::remove_file(path))
}

/// [`purge_reset_pins`] with the removal injected. Keeps going after a file it
/// cannot remove and returns the first error.
fn purge_with(
    data_dir: &Path,
    remove: impl Fn(&Path) -> std::io::Result<()>,
) -> Result<(), ServiceError> {
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(ServiceError::backend(format!("read reset directory: {e}"))),
    };
    let mut first_error = None;
    for entry in entries {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                first_error
                    .get_or_insert_with(|| ServiceError::backend(format!("read reset entry: {e}")));
                continue;
            }
        };
        let is_pin = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(PASSWORD_RESET_PREFIX));
        if is_pin && path.is_file() {
            match remove(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    first_error.get_or_insert_with(|| {
                        ServiceError::backend(format!("remove reset record: {e}"))
                    });
                }
                _ => {}
            }
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Every username receives the same response shape. Only a known local user
/// gets a recovery file; the path uses the entered name's invariant-uppercase
/// UTF-16 MD5, matching Jellyfin's built-in provider.
fn issue_reset_pin(
    data_dir: &Path,
    entered_username: &str,
    user_name: Option<&str>,
) -> Result<ForgotPasswordResult, ServiceError> {
    let expiration = chrono::Utc::now() + chrono::Duration::minutes(PIN_TTL_MINUTES);
    let hash = ferrofin_common::extensions::get_md5(
        &ferrofin_util::string_extensions::upper_invariant(entered_username),
    );
    let path = data_dir.join(format!("{PASSWORD_RESET_PREFIX}{}.json", hash.simple()));
    let pin_file = path.to_string_lossy().into_owned();
    if let Some(user_name) = user_name {
        let record = SerializablePasswordReset {
            expiration_date: expiration,
            pin: generate_reset_pin(),
            pin_file: pin_file.clone(),
            user_name: user_name.to_owned(),
        };
        std::fs::create_dir_all(data_dir)
            .map_err(|e| ServiceError::backend(format!("create reset directory: {e}")))?;
        let bytes = serde_json::to_vec(&record)
            .map_err(|e| ServiceError::backend(format!("serialize reset record: {e}")))?;
        ferrofin_util::file_helper::atomic_write(&path, &bytes)
            .map_err(|e| ServiceError::backend(format!("write reset record: {e}")))?;
    }
    Ok(ForgotPasswordResult {
        action: ForgotPasswordAction::PinCode,
        pin_file: Some(pin_file),
        pin_expiration_date: Some(expiration),
    })
}

/// Find matches and purge expired records. Matching files remain until their
/// password update succeeds, so a failed update does not consume recovery.
/// Also says whether any unexpired record is pending.
fn redeem_reset_pins(
    data_dir: &Path,
    entered_pin: &str,
) -> Result<(Vec<(String, PathBuf)>, bool), ServiceError> {
    let entered = normalize_pin(entered_pin);
    let mut matches = Vec::new();
    let mut live = false;
    let entries = match std::fs::read_dir(data_dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((matches, false)),
        Err(e) => return Err(ServiceError::backend(format!("read reset directory: {e}"))),
    };
    for entry in entries {
        let path = entry
            .map_err(|e| ServiceError::backend(format!("read reset entry: {e}")))?
            .path();
        if !path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(PASSWORD_RESET_PREFIX))
            || !path.is_file()
        {
            continue;
        }
        let bytes = std::fs::read(&path)
            .map_err(|e| ServiceError::backend(format!("read reset record: {e}")))?;
        let record = serde_json::from_slice::<Option<SerializablePasswordReset>>(&bytes)
            .map_err(|e| ServiceError::backend(format!("parse reset record: {e}")))?
            .ok_or_else(|| ServiceError::not_found("invalid reset record"))?;
        if record.expiration_date < chrono::Utc::now() {
            std::fs::remove_file(&path)
                .map_err(|e| ServiceError::backend(format!("remove expired reset: {e}")))?;
        } else {
            live = true;
            if pins_equal(&normalize_pin(&record.pin), &entered) {
                matches.push((record.user_name, path));
            }
        }
    }
    Ok((matches, live))
}

/// The built-in provider, borrowing the user manager it belongs to for one
/// request (C# `DefaultPasswordResetProvider`).
pub(crate) struct DefaultPasswordResetProvider<'a> {
    users: &'a FerrofinUserManager,
}

impl<'a> DefaultPasswordResetProvider<'a> {
    /// The provider over `users`, whose
    /// [`with_password_reset_dir`](FerrofinUserManager::with_password_reset_dir)
    /// names the PIN files' directory.
    pub(crate) fn new(users: &'a FerrofinUserManager) -> Self {
        Self { users }
    }

    fn dir(&self) -> Result<&'a Path, ServiceError> {
        self.users
            .password_reset_dir()
            .ok_or_else(|| ServiceError::backend("no password-reset directory is configured"))
    }
}

#[async_trait]
impl PasswordResetManager for DefaultPasswordResetProvider<'_> {
    fn name(&self) -> &str {
        DEFAULT_PASSWORD_RESET_PROVIDER_NAME
    }

    fn id(&self) -> &str {
        DEFAULT_PASSWORD_RESET_PROVIDER_ID
    }

    async fn is_enabled(&self) -> Result<bool, ServiceError> {
        Ok(true)
    }

    async fn start_forgot_password_process(
        &self,
        user: Option<&UserEntity>,
        entered_username: &str,
        is_in_network: bool,
    ) -> Result<ForgotPasswordResult, ServiceError> {
        // Only an account that exists, asked for from the local network, gets
        // a file; everyone gets the same answer.
        let user_name = user
            .filter(|_| is_in_network)
            .map(|user| user.username.as_str());
        let dir = self.dir()?;
        // A redemption never reads a record half written.
        let _guard = self.users.password_reset_lock().lock().await;
        issue_reset_pin(dir, entered_username, user_name)
    }

    /// No matching request answers `success` false, which the user manager
    /// turns into upstream's `ResourceNotFoundException` (404) once no other
    /// provider redeems the PIN. A matched record whose account is gone, or
    /// whose password cannot be saved, stops the redemption with that error
    /// and keeps its file, as upstream's throw does.
    async fn redeem_password_reset_pin(&self, pin: &str) -> Result<PinRedeemResult, ServiceError> {
        let dir = self.dir()?;
        // Held through the password save and the file's removal, so two
        // redemptions of one PIN reset the password once.
        let _guard = self.users.password_reset_lock().lock().await;
        let mut users_reset = Vec::new();
        let (mut matches, live) = redeem_reset_pins(dir, pin)?;
        {
            let mut window = self
                .users
                .password_reset_failures()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !admit(
                &mut window,
                chrono::Utc::now(),
                MAX_FAILED_REDEMPTIONS,
                !matches.is_empty(),
                live,
                || purge_reset_pins(dir),
            ) {
                matches.clear();
            }
        }
        for (user_name, path) in matches {
            let user = self
                .users
                .get_user_by_name(&user_name)
                .await?
                .ok_or_else(|| ServiceError::not_found("user for recovery record"))?;
            let user_id = Uuid::parse_str(&user.id)
                .map_err(|error| ServiceError::backend(error.to_string()))?;
            // Writes the "Password has been changed" entry, as C#'s does.
            self.users.change_password(user_id, pin).await?;
            users_reset.push(user.username);
            std::fs::remove_file(path)
                .map_err(|e| ServiceError::backend(format!("remove consumed reset: {e}")))?;
        }
        Ok(PinRedeemResult {
            success: !users_reset.is_empty(),
            users_reset,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FailureWindow, PASSWORD_RESET_PREFIX, SerializablePasswordReset, admit, generate_reset_pin,
        issue_reset_pin, normalize_pin, on_miss, pins_equal, purge_reset_pins, redeem_reset_pins,
    };
    use ferrofin_model::users::ForgotPasswordAction;
    use ferrofin_traits::error::ServiceError;

    #[test]
    fn reset_pin_format_and_normalization() {
        let pin = generate_reset_pin();
        // `XX-XX-XX-XX`: 8 hex digits in four dash-separated pairs.
        let parts: Vec<&str> = pin.split('-').collect();
        assert_eq!(parts.len(), 4);
        assert!(
            parts
                .iter()
                .all(|p| p.len() == 2 && p.chars().all(|c| c.is_ascii_hexdigit()))
        );
        assert_eq!(normalize_pin("1a-2b"), "1a2b");
        assert_ne!(normalize_pin("AA-BB"), normalize_pin("aa-bb"));
    }

    #[test]
    fn issue_then_redeem_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let result = issue_reset_pin(dir.path(), "aLiCe", Some("alice")).unwrap();
        assert_eq!(result.action, ForgotPasswordAction::PinCode);
        assert!(result.pin_expiration_date.is_some());
        let file = std::path::PathBuf::from(result.pin_file.unwrap());
        let expected = dir.path().join(format!(
            "{PASSWORD_RESET_PREFIX}{}.json",
            ferrofin_common::extensions::get_md5("ALICE").simple()
        ));
        assert_eq!(file, expected);
        let record: SerializablePasswordReset =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        let found = redeem_reset_pins(dir.path(), "wrong").unwrap().0;
        assert!(found.is_empty(), "{found:?}");
        let found = redeem_reset_pins(dir.path(), "").unwrap().0;
        assert!(found.is_empty(), "{found:?}");
        assert_eq!(
            redeem_reset_pins(dir.path(), &record.pin.replace('-', ""))
                .unwrap()
                .0,
            vec![("alice".to_owned(), file.clone())]
        );
        assert!(
            file.exists(),
            "only a successfully applied reset consumes the file"
        );
        let absent = issue_reset_pin(dir.path(), "unknown", None).unwrap();
        assert_eq!(absent.action, ForgotPasswordAction::PinCode);
        assert!(!std::path::Path::new(&absent.pin_file.unwrap()).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn expired_record_is_deleted_and_never_matches() {
        let dir = tempfile::tempdir().unwrap();
        let record = SerializablePasswordReset {
            expiration_date: chrono::Utc::now() - chrono::Duration::minutes(1),
            pin: "AA-BB-CC-DD".to_owned(),
            pin_file: String::new(),
            user_name: "bob".to_owned(),
        };
        let file = dir
            .path()
            .join(format!("{PASSWORD_RESET_PREFIX}user-2.json"));
        std::fs::write(&file, serde_json::to_vec(&record).unwrap()).unwrap();

        // Even with the correct pin, an expired record yields no match and is purged.
        let found = redeem_reset_pins(dir.path(), "AA-BB-CC-DD").unwrap().0;
        assert!(found.is_empty(), "{found:?}");
        assert!(!file.exists());
    }

    #[test]
    fn redeem_on_missing_dir_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let found = redeem_reset_pins(&missing, "AA-BB-CC-DD").unwrap().0;
        assert!(found.is_empty(), "{found:?}");
    }

    #[test]
    fn pins_equal_compares_whole_values() {
        assert!(pins_equal("AABBCCDD", "AABBCCDD"));
        assert!(!pins_equal("AABBCCDD", "AABBCCDE"));
        assert!(!pins_equal("AABBCCDD", "AABBCC"));
        assert!(!pins_equal("AABBCC", "AABBCCDD"));
        assert!(!pins_equal("", "A"));
        assert!(pins_equal("", ""));
    }

    fn at(minutes: i64) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::UNIX_EPOCH + chrono::Duration::minutes(minutes)
    }

    #[test]
    fn failure_window_trips_at_cap_and_expires_after_a_pin_lifetime() {
        let mut w = FailureWindow::default();
        assert!(!w.record_miss(at(0), 3));
        assert!(!w.record_miss(at(10), 3));
        assert!(w.record_miss(at(29), 3), "inside the window");
        let mut w = FailureWindow::default();
        assert!(!w.record_miss(at(0), 3));
        assert!(!w.record_miss(at(10), 3));
        // 30 minutes after the first miss: a fresh window starts.
        assert!(!w.record_miss(at(30), 3));
        assert!(!w.record_miss(at(31), 3));
        assert!(w.record_miss(at(32), 3));
    }

    #[test]
    fn purge_runs_at_cap_and_count_restarts_only_when_it_succeeds() {
        let mut w = FailureWindow::default();
        let mut purges = 0;
        for _ in 0..2 {
            on_miss(&mut w, at(0), 3, || {
                purges += 1;
                Ok(())
            });
        }
        assert_eq!(purges, 0);
        // A failing purge keeps the count, so the next miss retries it.
        on_miss(&mut w, at(0), 3, || {
            purges += 1;
            Err(ServiceError::backend("denied"))
        });
        on_miss(&mut w, at(0), 3, || {
            purges += 1;
            Ok(())
        });
        assert_eq!(purges, 2);
        // The successful purge restarted the count.
        on_miss(&mut w, at(0), 3, || {
            purges += 1;
            Ok(())
        });
        assert_eq!(purges, 2);
    }

    #[test]
    fn capped_window_answers_a_match_like_a_miss_until_a_purge_succeeds() {
        let mut w = FailureWindow::default();
        let fail = || Err(ServiceError::backend("denied"));
        for _ in 0..3 {
            assert!(!admit(&mut w, at(0), 3, false, true, fail));
        }
        // The purge failed, so the window stays at the cap: a match is refused.
        assert!(!admit(&mut w, at(1), 3, true, true, fail));
        // A purge that works restarts the window.
        assert!(!admit(&mut w, at(2), 3, true, true, || Ok(())));
        assert!(admit(&mut w, at(3), 3, true, true, fail));
        // An old count no longer blocks a match.
        let mut w = FailureWindow::default();
        for _ in 0..3 {
            admit(&mut w, at(0), 3, false, true, fail);
        }
        assert!(admit(&mut w, at(30), 3, true, true, fail));
    }

    #[test]
    fn purge_keeps_removing_after_a_failure_and_returns_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let blocked = dir.path().join(format!("{PASSWORD_RESET_PREFIX}a.json"));
        let other = dir.path().join(format!("{PASSWORD_RESET_PREFIX}b.json"));
        std::fs::write(&blocked, b"{}").unwrap();
        std::fs::write(&other, b"{}").unwrap();
        let result = super::purge_with(dir.path(), |path| {
            if path == blocked {
                Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            } else {
                std::fs::remove_file(path)
            }
        });
        assert!(result.is_err());
        assert!(blocked.exists());
        assert!(!other.exists(), "the other file is still removed");
    }

    #[test]
    fn scan_reports_whether_a_live_record_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!redeem_reset_pins(dir.path(), "x").unwrap().1);
        issue_reset_pin(dir.path(), "alice", Some("alice")).unwrap();
        assert!(redeem_reset_pins(dir.path(), "x").unwrap().1);
    }

    #[test]
    fn purge_removes_only_reset_files() {
        let dir = tempfile::tempdir().unwrap();
        let pin = dir.path().join(format!("{PASSWORD_RESET_PREFIX}x.json"));
        let other = dir.path().join("other.json");
        std::fs::write(&pin, b"{}").unwrap();
        std::fs::write(&other, b"{}").unwrap();
        purge_reset_pins(dir.path()).unwrap();
        assert!(!pin.exists());
        assert!(other.exists());
        purge_reset_pins(&dir.path().join("missing")).unwrap();
    }
}
