use eyre::Result;
use rusqlite::{self, OptionalExtension, Row};
use std::{
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{config, push::same_registration};

mod migrations;

pub struct MollySocketDb {
    db: Arc<Mutex<rusqlite::Connection>>,
}

#[derive(Clone)]
pub struct Connection {
    pub uuid: String,
    pub device_id: u32,
    pub password: String,
    pub endpoint: String,
    pub p256dh: Option<String>,
    pub auth: Option<String>,
    pub forbidden: bool,
    pub last_registration: OptTime,
}

impl Connection {
    pub fn new(uuid: String, device_id: u32, password: String, endpoint: String) -> Self {
        Connection {
            uuid,
            device_id,
            password,
            endpoint,
            p256dh: None,
            auth: None,
            forbidden: false,
            last_registration: OptTime::from(SystemTime::now()),
        }
    }

    pub fn with_keys(mut self, p256dh: Option<String>, auth: Option<String>) -> Self {
        self.p256dh = p256dh;
        self.auth = auth;
        self
    }
}

impl std::fmt::Debug for Connection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection")
            .field("uuid", &self.uuid)
            .field("device_id", &self.device_id)
            .field("password", &"[REDACTED]")
            .field("endpoint", &self.endpoint)
            .field("p256dh", &self.p256dh.as_ref().map(|_| "[REDACTED]"))
            .field("auth", &self.auth.as_ref().map(|_| "[REDACTED]"))
            .field("forbidden", &self.forbidden)
            .field("last_registration", &self.last_registration)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct OptTime(pub Option<SystemTime>);

impl From<&OptTime> for i64 {
    fn from(i: &OptTime) -> i64 {
        let instant = match i.0 {
            Some(instant) => instant,
            None => return 0,
        };
        match instant.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_secs() as i64,
            Err(_) => 0,
        }
    }
}

impl From<i64> for OptTime {
    fn from(i: i64) -> OptTime {
        if i == 0 {
            return OptTime(None);
        }
        let duration = Duration::from_secs(i as u64);
        OptTime(UNIX_EPOCH.checked_add(duration))
    }
}

impl From<SystemTime> for OptTime {
    fn from(t: SystemTime) -> Self {
        OptTime(Some(t))
    }
}

impl Connection {
    fn map(row: &Row) -> rusqlite::Result<Connection> {
        Ok(Connection {
            uuid: row.get(0)?,
            device_id: row.get(1)?,
            password: row.get(2)?,
            endpoint: row.get(3)?,
            p256dh: row.get(4)?,
            auth: row.get(5)?,
            forbidden: row.get(6)?,
            last_registration: OptTime::from(row.get::<usize, i64>(7)?),
        })
    }
}

impl MollySocketDb {
    pub fn new() -> Result<MollySocketDb> {
        Self::new_at(config::get_db())
    }

    fn new_at(path: &str) -> Result<MollySocketDb> {
        let mut db = rusqlite::Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "
CREATE TABLE IF NOT EXISTS connections(
    uuid TEXT UNIQUE ON CONFLICT REPLACE,
    device_id INTEGER,
    password TEXT,
    endpoint TEXT,
    forbidden BOOLEAN NOT NULL CHECK (forbidden IN (0, 1)),
    last_registration INTEGER,
    p256dh TEXT,
    auth TEXT
)
            ",
        )?;
        {
            let mut stmt = tx.prepare("PRAGMA table_info(connections)")?;
            let columns = stmt
                .query_map([], |row| row.get::<_, String>(1))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if !columns.iter().any(|column| column == "p256dh") {
                tx.execute("ALTER TABLE connections ADD COLUMN p256dh TEXT", [])?;
            }
            if !columns.iter().any(|column| column == "auth") {
                tx.execute("ALTER TABLE connections ADD COLUMN auth TEXT", [])?;
            }
        }
        tx.commit()?;
        Ok(MollySocketDb {
            db: Arc::new(Mutex::new(db)),
        })
    }

    pub fn add(&self, co: &Connection) -> Result<()> {
        self.write_registration(co, |_| true)
    }

    /// Apply an HTTP registration only while the row used to authorize it is current.
    pub fn replace_registration(
        &self,
        co: &Connection,
        previous: Option<&Connection>,
    ) -> Result<()> {
        self.write_registration(co, |current| match (previous, current) {
            (None, None) => true,
            (Some(previous), Some(current)) => {
                previous.forbidden == current.forbidden && same_registration(previous, current)
            }
            _ => false,
        })
    }

    fn write_registration(
        &self,
        co: &Connection,
        is_current: impl FnOnce(Option<&Connection>) -> bool,
    ) -> Result<()> {
        if co.p256dh.is_some() != co.auth.is_some() {
            return Err(eyre::eyre!("p256dh and auth must be stored together"));
        }
        let mut db = self.db.lock().unwrap();
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let current = Self::read_connection(&tx, &co.uuid)?;
        if !is_current(current.as_ref()) {
            return Err(eyre::eyre!("registration changed before it could be saved"));
        }
        if co.p256dh.is_none()
            && current.is_some_and(|row| row.p256dh.is_some() || row.auth.is_some())
        {
            return Err(eyre::eyre!(
                "refusing to replace keyed connection with keyless registration"
            ));
        }
        tx.execute(
            "INSERT INTO connections(uuid, device_id, password, endpoint, forbidden, last_registration, p256dh, auth)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?);",
            rusqlite::params![co.uuid, co.device_id, co.password, co.endpoint,
                co.forbidden, i64::from(&co.last_registration), co.p256dh, co.auth]
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Mark a worker's registration forbidden only while its snapshot is still current.
    pub fn mark_forbidden(&self, expected: &Connection) -> Result<bool> {
        let changed = self.db.lock().unwrap().execute(
            "UPDATE connections SET forbidden = 1
             WHERE uuid = ?1 AND device_id = ?2 AND password = ?3 AND endpoint = ?4
               AND p256dh IS ?5 AND auth IS ?6",
            rusqlite::params![
                expected.uuid,
                expected.device_id,
                expected.password,
                expected.endpoint,
                expected.p256dh,
                expected.auth
            ],
        )?;
        Ok(changed != 0)
    }

    pub fn update_last_registration(&self, uuid: &str) -> Result<()> {
        let now = OptTime::from(SystemTime::now());
        self.db.lock().unwrap().execute(
            "UPDATE connections
            SET last_registration = ?
            WHERE uuid = ?;",
            [&i64::from(&now).to_string(), uuid],
        )?;
        Ok(())
    }

    pub fn list(&self) -> Result<Vec<Connection>> {
        self.db
            .lock()
            .unwrap()
            .prepare("SELECT uuid, device_id, password, endpoint, p256dh, auth, forbidden, last_registration FROM connections;")?
            .query_and_then([], |row| Ok(Connection::map(row)?))?
            .collect::<Result<Vec<Connection>>>()
    }

    pub fn get(&self, uuid: &str) -> Result<Connection> {
        Ok(self
            .get_optional(uuid)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?)
    }

    pub fn get_optional(&self, uuid: &str) -> Result<Option<Connection>> {
        Ok(Self::read_connection(&self.db.lock().unwrap(), uuid)?)
    }

    fn read_connection(
        db: &rusqlite::Connection,
        uuid: &str,
    ) -> rusqlite::Result<Option<Connection>> {
        db.query_row(
            "SELECT uuid, device_id, password, endpoint, p256dh, auth, forbidden, last_registration FROM connections WHERE uuid=?1 LIMIT 1",
            [uuid],
            Connection::map,
        )
        .optional()
    }

    pub fn rm(&self, uuid: &str) -> Result<()> {
        self.db
            .lock()
            .unwrap()
            .execute("DELETE FROM connections WHERE uuid=?1;", [&uuid])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_db() {
        config::load_config(None);
        let db = MollySocketDb::new().unwrap();
        let uuid = "0d2ff653-3d88-43de-bcdb-f6657d3484e4";
        db.add(&Connection::new(
            String::from(uuid),
            1,
            String::from("pass"),
            String::from("http://0.0.0.0/"),
        ))
        .unwrap();
        assert!(db
            .list()
            .unwrap()
            .iter()
            .map(|co| &co.uuid)
            .any(|row_uuid| row_uuid == uuid));
        let keyed = Connection::new(
            String::from(uuid),
            1,
            String::from("pass"),
            String::from("http://0.0.0.0/"),
        )
        .with_keys(Some(String::from("public")), Some(String::from("auth")));
        db.add(&keyed).unwrap();
        assert!(db
            .add(&Connection::new(
                String::from(uuid),
                1,
                String::from("pass"),
                String::from("http://0.0.0.0/"),
            ))
            .is_err());
        assert_eq!(db.get(uuid).unwrap().p256dh.as_deref(), Some("public"));
        db.rm(uuid).unwrap();
    }

    fn test_path(name: &str) -> String {
        format!(
            "{}/mollysocket-{name}-{}-{}.sqlite",
            std::env::temp_dir().display(),
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        )
    }

    #[test]
    fn stale_http_authorization_cannot_restore_replaced_credentials() {
        let db = MollySocketDb::new_at(":memory:").unwrap();
        let registration = |device_id, password: &str, auth: &str| {
            Connection::new(
                "account".into(),
                device_id,
                password.into(),
                "https://push.example/same-endpoint".into(),
            )
            .with_keys(Some("public".into()), Some(auth.into()))
        };
        let first = registration(1, "old-password", "first-auth");
        db.replace_registration(&first, None).unwrap();
        let before = db.get(&first.uuid).unwrap();
        let rotation = registration(1, "old-password", "rotated-auth");
        assert!(db.mark_forbidden(&before).unwrap());
        assert!(db.replace_registration(&rotation, Some(&before)).is_err());

        let forbidden = db.get(&first.uuid).unwrap();
        let replacement = registration(2, "new-password", "new-auth");
        db.replace_registration(&replacement, Some(&forbidden))
            .unwrap();
        assert!(db.replace_registration(&rotation, Some(&before)).is_err());
        assert!(db.replace_registration(&rotation, None).is_err());
        let committed = db.get(&first.uuid).unwrap();
        assert!(same_registration(&replacement, &committed));
        assert!(!committed.forbidden);
    }

    #[test]
    fn stale_legacy_write_cannot_replace_registration_from_another_connection() {
        let path = test_path("stale-write");
        let db = MollySocketDb::new_at(&path).unwrap();
        let initial = Connection::new(
            "stale-write".into(),
            1,
            "password".into(),
            "https://old.example/push".into(),
        );
        db.add(&initial).unwrap();
        let stale = db.get("stale-write").unwrap();

        let external = rusqlite::Connection::open(&path).unwrap();
        external
            .execute(
                "UPDATE connections SET endpoint = ?1, p256dh = ?2, auth = ?3 WHERE uuid = ?4",
                rusqlite::params![
                    "https://new.example/push",
                    "new-public",
                    "new-auth",
                    "stale-write"
                ],
            )
            .unwrap();
        assert!(db.add(&stale).is_err());
        assert!(!db.mark_forbidden(&stale).unwrap());
        let after = db.get("stale-write").unwrap();
        assert_eq!(after.endpoint, "https://new.example/push");
        assert_eq!(after.p256dh.as_deref(), Some("new-public"));
        assert_eq!(after.auth.as_deref(), Some("new-auth"));

        let rotated = Connection::new(
            "stale-write".into(),
            1,
            "password".into(),
            after.endpoint.clone(),
        )
        .with_keys(Some("rotated-public".into()), Some("rotated-auth".into()));
        db.add(&rotated).unwrap();
        let after_rotation = db.get("stale-write").unwrap();
        assert_eq!(after_rotation.endpoint, after.endpoint);
        assert_eq!(after_rotation.p256dh.as_deref(), Some("rotated-public"));
        assert_eq!(after_rotation.auth.as_deref(), Some("rotated-auth"));

        external
            .execute(
                "UPDATE connections SET p256dh = NULL WHERE uuid = ?1",
                ["stale-write"],
            )
            .unwrap();
        assert!(db
            .add(&Connection::new(
                "stale-write".into(),
                1,
                "password".into(),
                "https://legacy.example/push".into(),
            ))
            .is_err());
        let incomplete = db.get("stale-write").unwrap();
        assert_eq!(incomplete.endpoint, after.endpoint);
        assert_eq!(incomplete.p256dh, None);
        assert_eq!(incomplete.auth.as_deref(), Some("rotated-auth"));
        assert!(crate::push::PushTarget::from_connection(&incomplete).is_err());
        drop(external);
        drop(db);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn concurrent_opens_atomically_finish_a_partial_legacy_migration() {
        let path = test_path("partial-migration");
        let old = rusqlite::Connection::open(&path).unwrap();
        old.execute_batch(
            "CREATE TABLE connections(
                uuid TEXT UNIQUE ON CONFLICT REPLACE,
                device_id INTEGER,
                password TEXT,
                endpoint TEXT,
                forbidden BOOLEAN NOT NULL CHECK (forbidden IN (0, 1)),
                last_registration INTEGER,
                p256dh TEXT
            );",
        )
        .unwrap();
        drop(old);
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                std::thread::spawn(move || MollySocketDb::new_at(&path).unwrap())
            })
            .collect();
        let opened: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        let columns: Vec<String> = opened[0]
            .db
            .lock()
            .unwrap()
            .prepare("PRAGMA table_info(connections)")
            .unwrap()
            .query_map([], |row| row.get(1))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(columns.iter().any(|column| column == "p256dh"));
        assert!(columns.iter().any(|column| column == "auth"));
        drop(opened);
        std::fs::remove_file(path).unwrap();
    }
}
