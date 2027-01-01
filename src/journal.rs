use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};

use crate::config::{Config, valid_id};
use crate::edits::EditPlan;
use crate::immich::{Asset, Location};

const APPLICATION_ID: i32 = 0x4950_5359;
const VERSION: i32 = 5;
const ADD_MATCH_AND_PRIORITY: &str = "
    ALTER TABLE request ADD COLUMN matched_motion TEXT;
    ALTER TABLE binding ADD COLUMN reverse_first INTEGER NOT NULL DEFAULT 0 CHECK(reverse_first IN (0,1));";
const ADD_UPLOAD_DUPLICATE: &str = "ALTER TABLE request ADD COLUMN upload_duplicate INTEGER NOT NULL DEFAULT 0 CHECK(upload_duplicate IN (0,1));";
const ADD_MOTION_UPLOAD: &str = "ALTER TABLE request ADD COLUMN motion_upload TEXT;";
const IO: &str = "cannot read or write delivery journal";

pub struct Journal {
    db: Connection,
    _lock: File,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Intent {
    pub source: Asset,
    pub checksum: String,
    pub capture: DateTime<Utc>,
    pub local_capture: DateTime<Utc>,
    pub album_updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_location: Option<Location>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_source: Option<EditedSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub motion: Option<MotionSource>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct MotionSource {
    pub asset: Asset,
    pub checksum: String,
    pub capture: DateTime<Utc>,
    pub local_capture: DateTime<Utc>,
    pub location: Option<Location>,
}

impl MotionSource {
    pub fn matches_still(&self, still: &Asset) -> bool {
        still.kind == "IMAGE"
            && !still.is_edited
            && still.live_photo_video_id.as_ref() == Some(&self.asset.id)
            && valid_id(&self.asset.id)
            && self.asset.id != still.id
            && self.asset.owner_id == still.owner_id
            && self.asset.kind == "VIDEO"
            && self.asset.visibility == "hidden"
            && !self.asset.is_offline
            && !self.asset.is_trashed
            && !self.asset.is_edited
            && self.asset.live_photo_video_id.is_none()
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditedSource {
    pub checksum: String,
    pub plan: EditPlan,
}

impl Intent {
    pub fn source_checksum(&self) -> &str {
        self.edited_source
            .as_ref()
            .map_or(&self.checksum, |source| &source.checksum)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum State {
    Pending,
    Uploading,
    Confirmed,
    Cleaning,
    Cleaned,
    Review,
}

pub struct Request {
    pub intent: Intent,
    pub state: State,
    pub destination: Option<String>,
    pub upload_duplicate: bool,
    pub motion_upload: MotionUpload,
    pub matched_motion: Option<String>,
}

impl Request {
    pub fn has_pending_recovery_evidence(&self) -> bool {
        self.destination.is_some() || matches!(self.motion_upload, MotionUpload::Created(_))
    }
}

#[derive(PartialEq, Eq)]
pub enum MotionUpload {
    NotStarted,
    Unconfirmed,
    Created(String),
}

#[derive(Debug)]
pub struct JournalError(pub &'static str);

impl From<rusqlite::Error> for JournalError {
    fn from(_: rusqlite::Error) -> Self {
        Self(IO)
    }
}

impl Journal {
    pub fn open(path: &Path, config: &Config) -> Result<Self, &'static str> {
        let parent = path.parent().ok_or(IO)?.canonicalize().map_err(|_| IO)?;
        let path = parent.join(path.file_name().ok_or(IO)?);
        let (lock, created) = lock_file(&path)?;
        let mut db = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| IO)?;
        db.busy_timeout(Duration::from_secs(3)).map_err(|_| IO)?;
        let mode = db
            .pragma_query_value(None, "journal_mode", |row| row.get::<_, String>(0))
            .map_err(|_| IO)?;
        if mode != "delete" {
            return Err("unsupported SQLite journal mode");
        }
        db.pragma_update(None, "synchronous", "EXTRA")
            .map_err(|_| IO)?;

        let mut accounts = [
            (&config.a.user_id, &config.a.send_album_id),
            (&config.b.user_id, &config.b.send_album_id),
        ];
        accounts.sort_unstable();
        let scope = serde_json::to_string(&(config.origin.as_str(), accounts)).map_err(|_| IO)?;
        if created {
            let tx = db.transaction().map_err(|_| IO)?;
            tx.execute_batch(
                "CREATE TABLE binding (id INTEGER PRIMARY KEY CHECK(id = 1), scope TEXT NOT NULL) STRICT;
                 CREATE TABLE request (
                     sender TEXT NOT NULL,
                     asset TEXT NOT NULL,
                     intent TEXT NOT NULL,
                     state TEXT NOT NULL CHECK(state IN ('PENDING','UPLOADING','CONFIRMED','CLEANING','CLEANED','REVIEW')),
                     destination TEXT,
                     PRIMARY KEY (sender, asset)
                 ) STRICT;
                 CREATE INDEX active_request ON request(sender) WHERE state <> 'CLEANED';",
            ).map_err(|_| IO)?;
            tx.execute_batch(ADD_UPLOAD_DUPLICATE).map_err(|_| IO)?;
            tx.execute_batch(ADD_MOTION_UPLOAD).map_err(|_| IO)?;
            tx.execute_batch(ADD_MATCH_AND_PRIORITY).map_err(|_| IO)?;
            tx.pragma_update(None, "application_id", APPLICATION_ID)
                .map_err(|_| IO)?;
            tx.pragma_update(None, "user_version", VERSION)
                .map_err(|_| IO)?;
            tx.execute("INSERT INTO binding (id, scope) VALUES (1, ?1)", [&scope])
                .map_err(|_| IO)?;
            tx.commit().map_err(|_| IO)?;
            File::open(parent)
                .and_then(|dir| dir.sync_all())
                .map_err(|_| IO)?;
            eprintln!("journal: initialized new delivery history");
        } else {
            let app = db.pragma_query_value(None, "application_id", |row| row.get::<_, i32>(0));
            let version = db
                .pragma_query_value(None, "user_version", |row| row.get::<_, i32>(0))
                .map_err(|_| IO)?;
            if app.map_err(|_| IO)? != APPLICATION_ID || !(1..=VERSION).contains(&version) {
                return Err("unrecognized journal format or version");
            }
            let stored: String = db
                .query_row("SELECT scope FROM binding WHERE id = 1", [], |row| {
                    row.get(0)
                })
                .map_err(|_| IO)?;
            if stored != scope {
                return Err("journal is bound to another server, account or Send album");
            }
            if version < VERSION {
                let tx = db.transaction().map_err(|_| IO)?;
                if version == 1 {
                    tx.execute_batch(ADD_UPLOAD_DUPLICATE).map_err(|_| IO)?;
                }
                if version < 3 {
                    tx.execute_batch(ADD_MOTION_UPLOAD).map_err(|_| IO)?;
                }
                if version < 4 {
                    tx.execute_batch(ADD_MATCH_AND_PRIORITY).map_err(|_| IO)?;
                }
                // A new lookup could authorize replacing a match deleted after the earlier lookup.
                tx.execute(
                    "UPDATE request SET state = 'REVIEW'
                     WHERE state = 'PENDING' AND destination IS NULL AND motion_upload IS NULL",
                    [],
                )
                .map_err(|_| IO)?;
                tx.pragma_update(None, "user_version", VERSION)
                    .map_err(|_| IO)?;
                tx.commit().map_err(|_| IO)?;
            }
        }
        Ok(Self { db, _lock: lock })
    }

    pub fn take_reverse_first(&self) -> Result<bool, JournalError> {
        let reverse = self.db.query_row(
            "SELECT reverse_first FROM binding WHERE id = 1",
            [],
            |row| row.get(0),
        )?;
        one_row(self.db.execute(
            "UPDATE binding SET reverse_first = 1 - reverse_first WHERE id = 1",
            [],
        )?)?;
        Ok(reverse)
    }

    pub fn active(&self, sender: &str) -> Result<BTreeMap<String, Request>, JournalError> {
        let mut stmt = self.db.prepare(
            "SELECT asset, intent, state, destination, upload_duplicate, motion_upload, matched_motion FROM request WHERE sender = ?1 AND state <> 'CLEANED'",
        )?;
        let mut rows = stmt.query([sender])?;
        let mut active = BTreeMap::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let encoded: String = row.get(1)?;
            let intent: Intent = serde_json::from_str(&encoded).map_err(|_| JournalError(IO))?;
            let state = State::parse(&row.get::<_, String>(2)?)?;
            let destination: Option<String> = row.get(3)?;
            let upload_duplicate: bool = row.get(4)?;
            let motion_upload = match row.get::<_, Option<String>>(5)? {
                None => MotionUpload::NotStarted,
                Some(id) if id.is_empty() => MotionUpload::Unconfirmed,
                Some(id) if valid_id(&id) => MotionUpload::Created(id),
                _ => return Err(JournalError("invalid motion upload record")),
            };
            let matched_motion: Option<String> = row.get(6)?;
            if id != intent.source.id
                || !valid_id(&id)
                || intent.source.owner_id != sender
                || intent.source.is_edited != intent.edited_source.is_some()
                || intent.source.live_photo_video_id.is_some() != intent.motion.is_some()
                || intent
                    .motion
                    .as_ref()
                    .is_some_and(|motion| !motion.matches_still(&intent.source))
                || (intent.motion.is_none() && motion_upload != MotionUpload::NotStarted)
                || (intent.motion.is_some()
                    && state == State::Uploading
                    && !matches!(motion_upload, MotionUpload::Created(_)))
                || intent.edited_source.as_ref().is_some_and(|source| {
                    !source.plan.is_valid() || source.checksum == intent.checksum
                })
                || destination.as_deref().is_some_and(|id| !valid_id(id))
                || matched_motion.as_ref().is_some_and(|id| {
                    !valid_id(id)
                        || intent.motion.is_none()
                        || destination.is_none()
                        || state == State::Uploading
                        || upload_duplicate
                        || match &motion_upload {
                            MotionUpload::Unconfirmed => true,
                            MotionUpload::Created(created) => created != id,
                            MotionUpload::NotStarted => false,
                        }
                })
                || (state == State::Pending
                    && destination.is_some()
                    && (upload_duplicate || intent.motion.is_some() != matched_motion.is_some()))
                || ((upload_duplicate || matches!(state, State::Confirmed | State::Cleaning))
                    && destination.is_none())
            {
                return Err(JournalError("invalid delivery record"));
            }
            active.insert(
                id,
                Request {
                    intent,
                    state,
                    destination,
                    upload_duplicate,
                    motion_upload,
                    matched_motion,
                },
            );
        }
        Ok(active)
    }

    pub fn has_recoverable_peer(&self, intent: &Intent) -> Result<bool, JournalError> {
        Ok(self
            .active(&intent.source.owner_id)?
            .into_iter()
            .any(|(id, peer)| {
                id != intent.source.id
                    && peer.intent.album_updated_at == intent.album_updated_at
                    && match peer.state {
                        State::Uploading | State::Confirmed => true,
                        State::Pending => peer.has_pending_recovery_evidence(),
                        State::Cleaning | State::Cleaned | State::Review => false,
                    }
            }))
    }

    pub fn start(&self, intent: Intent) -> Result<Request, JournalError> {
        let json = serde_json::to_string(&intent).map_err(|_| JournalError(IO))?;
        let changed = self.db.execute(
            "INSERT INTO request (sender, asset, intent, state) VALUES (?1, ?2, ?3, 'PENDING')
             ON CONFLICT(sender, asset) DO UPDATE SET intent = excluded.intent, state = 'PENDING', destination = NULL, upload_duplicate = 0, motion_upload = NULL, matched_motion = NULL
             WHERE request.state = 'CLEANED'",
            params![intent.source.owner_id, intent.source.id, json],
        )?;
        one_row(changed)?;
        Ok(Request {
            intent,
            state: State::Pending,
            destination: None,
            upload_duplicate: false,
            motion_upload: MotionUpload::NotStarted,
            matched_motion: None,
        })
    }

    pub fn record_match(
        &self,
        row: &mut Request,
        id: &str,
        motion: Option<&str>,
    ) -> Result<(), JournalError> {
        if row.state != State::Pending
            || row.destination.is_some()
            || row.intent.motion.is_some() != motion.is_some()
        {
            return Err(JournalError("unexpected recipient match"));
        }
        one_row(self.db.execute(
            "UPDATE request SET destination = ?1, matched_motion = ?2
             WHERE sender = ?3 AND asset = ?4 AND state = 'PENDING' AND destination IS NULL",
            params![id, motion, row.intent.source.owner_id, row.intent.source.id],
        )?)?;
        row.destination = Some(id.into());
        row.matched_motion = motion.map(str::to_owned);
        Ok(())
    }

    pub fn begin_motion(&self, row: &mut Request) -> Result<(), JournalError> {
        if row.intent.motion.is_none()
            || row.state != State::Pending
            || row.destination.is_some()
            || row.motion_upload != MotionUpload::NotStarted
        {
            return Err(JournalError("unexpected motion upload start"));
        }
        one_row(self.db.execute(
            "UPDATE request SET motion_upload = '' WHERE sender = ?1 AND asset = ?2 AND state = 'PENDING' AND motion_upload IS NULL",
            params![row.intent.source.owner_id, row.intent.source.id],
        )?)?;
        row.motion_upload = MotionUpload::Unconfirmed;
        Ok(())
    }

    pub fn record_created_motion(&self, row: &mut Request, id: String) -> Result<(), JournalError> {
        if row.state != State::Pending
            || row.motion_upload != MotionUpload::Unconfirmed
            || !valid_id(&id)
        {
            return Err(JournalError("unexpected motion upload result"));
        }
        one_row(self.db.execute(
            "UPDATE request SET motion_upload = ?1 WHERE sender = ?2 AND asset = ?3 AND state = 'PENDING' AND motion_upload = ''",
            params![id, row.intent.source.owner_id, row.intent.source.id],
        )?)?;
        row.motion_upload = MotionUpload::Created(id);
        Ok(())
    }

    pub fn record_destination(
        &self,
        row: &mut Request,
        id: String,
        upload_duplicate: bool,
    ) -> Result<(), JournalError> {
        if row.state != State::Uploading || row.destination.is_some() || !valid_id(&id) {
            return Err(JournalError("unexpected upload destination"));
        }
        let changed = self.db.execute(
            "UPDATE request SET destination = ?1, upload_duplicate = ?2
             WHERE sender = ?3 AND asset = ?4 AND state = 'UPLOADING' AND destination IS NULL",
            params![
                id,
                upload_duplicate,
                row.intent.source.owner_id,
                row.intent.source.id
            ],
        )?;
        one_row(changed)?;
        row.destination = Some(id);
        row.upload_duplicate = upload_duplicate;
        Ok(())
    }

    pub fn advance(
        &self,
        row: &mut Request,
        state: State,
        destination: Option<String>,
    ) -> Result<(), JournalError> {
        if !row.state.can_advance_to(state)
            || (state == State::Uploading && row.destination.is_some())
            || matches!((&row.destination, &destination), (Some(old), Some(new)) if old != new)
        {
            return Err(JournalError("unexpected delivery journal transition"));
        }
        let destination = destination.or_else(|| row.destination.clone());
        if matches!(state, State::Confirmed | State::Cleaning) && destination.is_none() {
            return Err(JournalError("missing confirmed destination"));
        }
        let changed = self.db.execute(
            "UPDATE request SET state = ?1, destination = ?2 WHERE sender = ?3 AND asset = ?4 AND state = ?5",
            params![state.as_str(), destination, row.intent.source.owner_id, row.intent.source.id, row.state.as_str()],
        )?;
        one_row(changed)?;
        row.state = state;
        row.destination = destination;
        Ok(())
    }
}

impl State {
    fn parse(value: &str) -> Result<Self, JournalError> {
        [
            Self::Pending,
            Self::Uploading,
            Self::Confirmed,
            Self::Cleaning,
            Self::Cleaned,
            Self::Review,
        ]
        .into_iter()
        .find(|state| state.as_str() == value)
        .ok_or(JournalError("unknown delivery state"))
    }

    fn can_advance_to(self, next: Self) -> bool {
        use State::*;
        matches!(
            (self, next),
            (Pending, Uploading | Confirmed)
                | (Uploading, Confirmed)
                | (Confirmed, Cleaning)
                | (Cleaning, Confirmed)
                | (Pending | Uploading | Confirmed | Cleaning, Review)
                | (Pending | Uploading | Confirmed | Cleaning | Review, Cleaned)
        )
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "PENDING",
            Self::Uploading => "UPLOADING",
            Self::Confirmed => "CONFIRMED",
            Self::Cleaning => "CLEANING",
            Self::Cleaned => "CLEANED",
            Self::Review => "REVIEW",
        }
    }
}

fn lock_file(path: &Path) -> Result<(File, bool), &'static str> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    let (file, created) = match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_file() => (options.open(path).map_err(|_| IO)?, false),
        Ok(_) => return Err("journal must be a regular file"),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            for suffix in ["-journal", "-wal", "-shm"] {
                let mut sidecar = path.as_os_str().to_owned();
                sidecar.push(suffix);
                if !matches!(fs::symlink_metadata(sidecar), Err(error) if error.kind() == ErrorKind::NotFound)
                {
                    return Err("journal is missing but SQLite sidecars exist");
                }
            }
            (options.create_new(true).open(path).map_err(|_| IO)?, true)
        }
        Err(_) => return Err(IO),
    };
    if file.metadata().map_err(|_| IO)?.nlink() != 1 {
        return Err("journal must not have hard links");
    }
    // SQLite's byte-range locks cannot cover network calls between commits.
    match file.try_lock() {
        Ok(()) => Ok((file, created)),
        Err(TryLockError::WouldBlock) => Err("another apply run holds the lock"),
        Err(TryLockError::Error(_)) => Err("cannot lock delivery journal"),
    }
}

fn one_row(changed: usize) -> Result<(), JournalError> {
    if changed == 1 {
        Ok(())
    } else {
        Err(JournalError("unexpected delivery journal state"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_location_json_preserves_exact_coordinates() {
        let location = Location::new(27.224662010006266, -70.25).unwrap();
        let saved = serde_json::to_string(&location).unwrap();
        let restored: Location = serde_json::from_str(&saved).unwrap();
        assert!(
            restored == location,
            "{saved} became {}",
            serde_json::to_string(&restored).unwrap()
        );
    }
}
