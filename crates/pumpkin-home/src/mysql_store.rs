//! The homes, in a MySQL or MariaDB database.
//!
//! One row per home, keyed by the player's uuid and the slot the home
//! occupies - the same shape the Paper plugin's `player_homes` table had, and
//! the same shape the SQLite backend uses.
//!
//! Only changed players are written, in one InnoDB transaction.

use std::collections::{BTreeMap, BTreeSet};

use crate::homes::{Home, PlayerHomes};
use crate::mysql::{Client, Error, quote};

/// The columns the homes are stored in, in the order the rows are read.
const COLUMNS: [&str; 11] = [
    "uuid",
    "home_number",
    "world",
    "dimension",
    "x",
    "y",
    "z",
    "yaw",
    "pitch",
    "name",
    "server_id",
];

/// The most bytes one multi-row `INSERT` may take.
///
/// Well under the client's 16 MB packet cap and the usual 16 MB
/// `max_allowed_packet`, and it leaves room for the statement's prefix.
const INSERT_BYTES: usize = 1_000_000;

/// The most rows one multi-row `INSERT` may hold.
const INSERT_ROWS: usize = 1_000;

/// One row's values, escaped exactly as a single-row `INSERT` wrote them.
fn row_values(uuid: &str, home: &Home) -> String {
    format!(
        "({})",
        [
            quote(uuid),
            home.home_number.to_string(),
            nullable(&home.world),
            nullable(&home.dimension),
            home.x.to_string(),
            home.y.to_string(),
            home.z.to_string(),
            home.yaw.to_string(),
            home.pitch.to_string(),
            nullable(&home.name),
            nullable(&home.server_id),
        ]
        .join(", ")
    )
}

/// An open MySQL or MariaDB database holding the homes.
#[derive(Debug)]
pub struct MySql {
    /// The connection the homes are read from and written to.
    client: Client,
    /// The table the homes live in.
    table: String,
}

impl MySql {
    /// Opens the database and creates the table if it is not there.
    ///
    /// # Errors
    ///
    /// Fails when the server cannot be reached, when it refuses the
    /// credentials, or when the table cannot be created.
    pub fn open(
        host: &str,
        port: u16,
        user: &str,
        password: &str,
        database: &str,
        table: &str,
    ) -> Result<Self, Error> {
        let table = identifier(table)?;
        let mut client = Client::connect(host, port, user, password, database)?;
        // Preserve the administrator's SQL modes while making truncation an error.
        client
            .execute("SET SESSION sql_mode = CONCAT(@@SESSION.sql_mode, ',STRICT_ALL_TABLES')")?;
        client.execute(&create_table(&table))?;
        let engines = client.query(&format!(
            "SELECT ENGINE FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = {}",
            quote(&table)
        ))?;
        require_innodb(&engines)?;
        Ok(Self { client, table })
    }

    pub fn open_source(
        host: &str,
        port: u16,
        user: &str,
        password: &str,
        database: &str,
        table: &str,
    ) -> Result<Self, Error> {
        let table = identifier(table)?;
        let client = Client::connect(host, port, user, password, database)?;
        Ok(Self { client, table })
    }

    /// Reads every home, grouped by the player they belong to.
    ///
    /// # Errors
    ///
    /// Fails when the query cannot be run or the rows cannot be read.
    pub fn read_all(&mut self) -> Result<BTreeMap<String, PlayerHomes>, Error> {
        let sql = format!(
            "SELECT {} FROM `{}` ORDER BY uuid, home_number",
            COLUMNS.join(", "),
            self.table
        );
        let rows = self.client.query(&sql)?;
        let mut players: BTreeMap<String, PlayerHomes> = BTreeMap::new();

        for row in rows {
            if row.len() != COLUMNS.len() {
                return Err(Error::Protocol("invalid home row column count".into()));
            }
            let uuid = row[0]
                .clone()
                .ok_or_else(|| Error::Protocol("NULL home UUID".into()))?;
            let home = Home {
                home_number: number(&row[1])?,
                world: row[2].clone(),
                dimension: row[3].clone(),
                x: number(&row[4])?,
                y: number(&row[5])?,
                z: number(&row[6])?,
                yaw: number(&row[7])?,
                pitch: number(&row[8])?,
                name: row[9].clone(),
                server_id: row[10].clone(),
            };
            players.entry(uuid).or_default().insert(home);
        }

        Ok(crate::store::normalize_players(players))
    }

    /// Writes the homes of the players in `touched`, and only those.
    ///
    /// A player who is no longer in `players` has their rows deleted, which is
    /// how a player who has lost their last home stops having any.
    ///
    /// # Errors
    ///
    /// Fails when a query cannot be run. A failed transaction is rolled back and
    /// reported as [`WriteError::RolledBack`], unless the rollback itself fails.
    /// If the connection breaks during COMMIT, its outcome is unknown and is
    /// reported as [`WriteError::Unknown`].
    pub fn write(
        &mut self,
        touched: &BTreeSet<String>,
        players: &BTreeMap<String, PlayerHomes>,
    ) -> Result<(), WriteError> {
        // Nothing has been written yet, so a failure here leaves the database
        // unchanged even though there is no transaction to roll back.
        self.client
            .execute("START TRANSACTION")
            .map_err(WriteError::RolledBack)?;
        if let Err(error) = self.write_rows(touched, players) {
            // A rollback that itself fails leaves the outcome unknown.
            return match self.client.execute("ROLLBACK") {
                Ok(()) => Err(WriteError::RolledBack(error)),
                Err(_) => Err(WriteError::Unknown(error)),
            };
        }
        // A broken COMMIT may or may not have committed.
        self.client.execute("COMMIT").map_err(WriteError::Unknown)
    }

    fn write_rows(
        &mut self,
        touched: &BTreeSet<String>,
        players: &BTreeMap<String, PlayerHomes>,
    ) -> Result<(), Error> {
        for uuid in touched {
            let delete = format!("DELETE FROM `{}` WHERE uuid = {}", self.table, quote(uuid));
            self.client.execute(&delete)?;

            let Some(player) = players.get(uuid) else {
                continue;
            };
            let prefix = format!(
                "INSERT INTO `{}` ({}) VALUES ",
                self.table,
                COLUMNS.join(", ")
            );
            let mut values = String::new();
            let mut rows = 0;
            for home in &player.homes {
                let row = row_values(uuid, home);
                // Flush before this statement would pass either limit. A single
                // row longer than the byte limit is still sent, on its own.
                if rows != 0 && (rows >= INSERT_ROWS || values.len() + row.len() + 2 > INSERT_BYTES)
                {
                    self.client.execute(&format!("{prefix}{values}"))?;
                    values.clear();
                    rows = 0;
                }
                if rows != 0 {
                    values.push_str(", ");
                }
                values.push_str(&row);
                rows += 1;
            }
            if rows != 0 {
                self.client.execute(&format!("{prefix}{values}"))?;
            }
        }
        Ok(())
    }
}

/// Why a homes write failed.
#[derive(Debug)]
pub enum WriteError {
    /// The transaction was rolled back, so the database is unchanged.
    RolledBack(Error),
    /// The connection broke during COMMIT, so whether it committed is unknown.
    Unknown(Error),
}

/// The statement that creates the table.
fn create_table(table: &str) -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS `{table}` (
            `uuid` VARCHAR(36) NOT NULL,
            `home_number` INT NOT NULL,
            `world` TEXT,
            `dimension` TEXT,
            `x` DOUBLE NOT NULL DEFAULT 0,
            `y` DOUBLE NOT NULL DEFAULT 0,
            `z` DOUBLE NOT NULL DEFAULT 0,
            `yaw` FLOAT NOT NULL DEFAULT 0,
            `pitch` FLOAT NOT NULL DEFAULT 0,
            `name` TEXT,
            `server_id` TEXT,
            PRIMARY KEY (`uuid`, `home_number`)
        ) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4"
    )
}

fn nullable(value: &Option<String>) -> String {
    value.as_deref().map_or_else(|| "NULL".into(), quote)
}

fn require_innodb(rows: &[crate::mysql::Row]) -> Result<(), Error> {
    if rows.len() == 1
        && rows[0].len() == 1
        && rows[0][0]
            .as_deref()
            .is_some_and(|engine| engine.eq_ignore_ascii_case("InnoDB"))
    {
        Ok(())
    } else {
        Err(Error::Protocol(
            "the homes table must use InnoDB for transactional saves".into(),
        ))
    }
}

fn number<T: std::str::FromStr>(value: &Option<String>) -> Result<T, Error> {
    value
        .as_deref()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::Protocol("invalid numeric home field".into()))
}

/// Checks a table name and gives it back.
///
/// A table name cannot be a value in a query, so it cannot be escaped the way
/// a value is: it is checked instead. Only letters, digits and underscores
/// are allowed, which is every name an admin would write.
fn identifier(table: &str) -> Result<String, Error> {
    let trimmed = table.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(Error::Protocol(
            "the table name must contain between 1 and 64 characters".to_string(),
        ));
    }
    if !trimmed
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_')
    {
        return Err(Error::Protocol(format!(
            "the table name `{trimmed}` may only hold letters, digits and underscores"
        )));
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::homes::Home;
    use crate::mysql::Row;

    /// Run against a disposable database using MODERNHOME_TEST_MYSQL_* settings.
    #[test]
    #[ignore = "requires a disposable MySQL/MariaDB database"]
    fn real_database_round_trip_and_rollback() {
        let setting = |key: &str| std::env::var(format!("MODERNHOME_TEST_MYSQL_{key}")).expect(key);
        let host = setting("HOST");
        let port = setting("PORT").parse().unwrap();
        let user = setting("USER");
        let password = setting("PASSWORD");
        let database = setting("DATABASE");
        let table = format!("modernhome_test_{}", std::process::id());
        let mut client = Client::connect(&host, port, &user, &password, &database).unwrap();
        let mut store = MySql::open(&host, port, &user, &password, &database, &table).unwrap();
        let modes = store.client.query("SELECT @@SESSION.sql_mode").unwrap();
        assert!(
            modes[0][0]
                .as_deref()
                .unwrap()
                .split(',')
                .any(|mode| mode == "STRICT_ALL_TABLES")
        );
        let mut home = Home::new(
            1,
            Some("world".into()),
            (1.25, 64.0, -4.75),
            (90.0, 1.0),
            Some("O'Brien\\雪🦀\n\0".into()),
            None,
        );
        home.dimension = None;
        let touched = BTreeSet::from(["00000000-0000-4000-8000-0000000000aa".to_string()]);
        let players = BTreeMap::from([(
            "00000000-0000-4000-8000-0000000000aa".to_string(),
            PlayerHomes {
                homes: vec![home.clone()],
            },
        )]);
        store.write(&touched, &players).unwrap();
        drop(store);
        let mut store = MySql::open(&host, port, &user, &password, &database, &table).unwrap();
        assert_eq!(
            store.read_all().unwrap()["00000000-0000-4000-8000-0000000000aa"].homes,
            vec![home.clone()]
        );
        client
            .execute("SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'")
            .unwrap();
        let text = "quote' slash\\\0雪";
        assert_eq!(
            client.query(&format!("SELECT {}", quote(text))).unwrap()[0][0].as_deref(),
            Some(text)
        );
        let trigger = format!("{table}_reject");
        client.execute(&format!("CREATE TRIGGER `{trigger}` BEFORE INSERT ON `{table}` FOR EACH ROW SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT = 'test rollback'")).unwrap();
        assert!(store.write(&touched, &players).is_err());
        assert_eq!(
            store.read_all().unwrap()["00000000-0000-4000-8000-0000000000aa"].homes,
            vec![home.clone()]
        );
        client
            .execute(&format!("DROP TRIGGER `{trigger}`"))
            .unwrap();
        let mut oversized = players.clone();
        oversized
            .get_mut("00000000-0000-4000-8000-0000000000aa")
            .unwrap()
            .homes[0]
            .name = Some("x".repeat(70_000));
        assert!(store.write(&touched, &oversized).is_err());
        assert_eq!(
            store.read_all().unwrap()["00000000-0000-4000-8000-0000000000aa"].homes,
            vec![home]
        );
        store.write(&touched, &BTreeMap::new()).unwrap();
        assert!(store.read_all().unwrap().is_empty());
        drop(store);
        client
            .execute(&format!("ALTER TABLE `{table}` ENGINE=MyISAM"))
            .unwrap();
        assert!(MySql::open(&host, port, &user, &password, &database, &table).is_err());
        client.execute(&format!("DROP TABLE `{table}`")).unwrap();
    }

    /// The rows the mock server answers a `SELECT` with.
    fn rows() -> Vec<Row> {
        vec![vec![
            Some("00000000-0000-4000-8000-00000000000a".to_string()),
            Some("1".to_string()),
            Some("world".to_string()),
            Some("minecraft:overworld".to_string()),
            Some("1.5".to_string()),
            Some("64".to_string()),
            Some("-3.25".to_string()),
            Some("90".to_string()),
            Some("0".to_string()),
            Some("base".to_string()),
            Some("server-1".to_string()),
        ]]
    }

    #[test]
    fn the_rows_are_read_into_the_homes() {
        let (host, port, _statements) = crate::mysql::testing::mock_server(rows());
        let mut database = MySql::open(&host, port, "user", "secret", "database", "homes")
            .expect("the database opens");

        let players = database.read_all().expect("the rows are read");
        assert_eq!(players.len(), 1);
        let home = players
            .get("00000000-0000-4000-8000-00000000000a")
            .and_then(|homes| homes.find(1))
            .expect("the home is there");
        assert_eq!(home.world.as_deref(), Some("world"));
        assert_eq!(home.dimension.as_deref(), Some("minecraft:overworld"));
        assert_eq!(home.x, 1.5);
        assert_eq!(home.name.as_deref(), Some("base"));
    }

    #[test]
    fn only_the_changed_player_is_written() {
        let (host, port, statements) = crate::mysql::testing::mock_server(rows());
        let mut database = MySql::open(&host, port, "user", "secret", "database", "homes")
            .expect("the database opens");

        let mut players: BTreeMap<String, PlayerHomes> = BTreeMap::new();
        let mut changed = BTreeSet::new();
        changed.insert("uuid-b".to_string());
        players.insert(
            "uuid-b".to_string(),
            PlayerHomes {
                homes: vec![Home::new(
                    2,
                    Some("world".to_string()),
                    (1.0, 2.0, 3.0),
                    (0.0, 0.0),
                    None,
                    None,
                )],
            },
        );

        database
            .write(&changed, &players)
            .expect("the rows are written");

        let seen: Vec<String> = std::iter::from_fn(|| {
            statements
                .recv_timeout(std::time::Duration::from_millis(200))
                .ok()
        })
        .collect();
        assert!(
            seen.iter().any(|sql| sql.contains(&format!(
                "DELETE FROM `homes` WHERE uuid = {}",
                quote("uuid-b")
            ))),
            "the player's rows are deleted first: {seen:?}"
        );
        assert!(
            seen.iter()
                .any(|sql| sql.contains("INSERT INTO `homes`") && sql.contains(&quote("uuid-b"))),
            "the home is written: {seen:?}"
        );
        assert!(
            !seen.iter().any(|sql| sql.contains(&quote("uuid-a"))),
            "another player's row is not touched: {seen:?}"
        );
    }

    /// A write of one home for one player, against a server that may refuse.
    fn write_against(fail: impl Fn(&str) -> bool + Send + 'static) -> Result<(), WriteError> {
        let (host, port, _statements) = crate::mysql::testing::mock_server_with(rows(), fail);
        let mut database = MySql::open(&host, port, "user", "secret", "database", "homes")
            .expect("the database opens");
        let uuid = "00000000-0000-4000-8000-00000000000b".to_string();
        let players = BTreeMap::from([(
            uuid.clone(),
            PlayerHomes {
                homes: vec![Home::new(1, None, (0.0, 0.0, 0.0), (0.0, 0.0), None, None)],
            },
        )]);
        database.write(&BTreeSet::from([uuid]), &players)
    }

    #[test]
    fn a_failed_insert_is_a_confirmed_rollback() {
        // The rollback succeeds, so the database is known to be unchanged.
        let error = write_against(|sql| sql.starts_with("INSERT")).expect_err("the insert fails");
        assert!(matches!(error, WriteError::RolledBack(_)));
    }

    #[test]
    fn a_failed_commit_has_an_unknown_outcome() {
        let error = write_against(|sql| sql == "COMMIT").expect_err("the commit fails");
        assert!(matches!(error, WriteError::Unknown(_)));
    }

    #[test]
    fn a_failed_rollback_has_an_unknown_outcome() {
        let error = write_against(|sql| sql.starts_with("INSERT") || sql == "ROLLBACK")
            .expect_err("the insert fails");
        assert!(matches!(error, WriteError::Unknown(_)));
    }

    /// A home with the given slot and a fixed position.
    fn home(number: i32) -> Home {
        Home::new(
            number,
            Some("world".to_string()),
            (1.0, 2.0, 3.0),
            (0.0, 0.0),
            None,
            None,
        )
    }

    /// Every statement the mock server received, in order.
    fn statements(receiver: &std::sync::mpsc::Receiver<String>) -> Vec<String> {
        std::iter::from_fn(|| {
            receiver
                .recv_timeout(std::time::Duration::from_millis(200))
                .ok()
        })
        .collect()
    }

    /// Opens a mock database and drains the statements opening it sent.
    fn mock_database() -> (MySql, std::sync::mpsc::Receiver<String>) {
        let (host, port, receiver) = crate::mysql::testing::mock_server(rows());
        let database = MySql::open(&host, port, "user", "secret", "database", "homes")
            .expect("the database opens");
        let _ = statements(&receiver);
        (database, receiver)
    }

    #[test]
    fn a_players_homes_are_one_insert() {
        let (mut database, receiver) = mock_database();
        let uuid = "00000000-0000-4000-8000-00000000000b";
        let mut homes = PlayerHomes::default();
        for number in 1..=3 {
            homes.insert(home(number));
        }
        database
            .write(
                &BTreeSet::from([uuid.to_string()]),
                &BTreeMap::from([(uuid.to_string(), homes)]),
            )
            .expect("the rows are written");

        let seen = statements(&receiver);
        assert_eq!(seen.len(), 4, "start, delete, insert, commit: {seen:?}");
        assert!(seen[1].starts_with("DELETE"));
        assert!(seen[2].starts_with("INSERT INTO `homes`"));
        assert_eq!(
            seen[2].matches(&quote(uuid)).count(),
            3,
            "one statement holds all three rows"
        );
    }

    #[test]
    fn a_long_home_list_is_split_at_the_row_limit() {
        let (mut database, receiver) = mock_database();
        let uuid = "00000000-0000-4000-8000-00000000000b";
        let mut homes = PlayerHomes::default();
        for number in 1..=INSERT_ROWS as i32 + 1 {
            homes.insert(home(number));
        }
        database
            .write(
                &BTreeSet::from([uuid.to_string()]),
                &BTreeMap::from([(uuid.to_string(), homes)]),
            )
            .expect("the rows are written");

        let inserts = statements(&receiver)
            .into_iter()
            .filter(|sql| sql.starts_with("INSERT"))
            .count();
        assert_eq!(inserts, 2, "one row over the limit makes a second insert");
    }

    #[test]
    fn a_wide_home_list_is_split_at_the_size_limit() {
        let (mut database, receiver) = mock_database();
        let uuid = "00000000-0000-4000-8000-00000000000b";
        let mut homes = PlayerHomes::default();
        for number in 1..=20 {
            let name = "x".repeat(60_000);
            homes.insert(Home::new(
                number,
                Some("world".to_string()),
                (1.0, 2.0, 3.0),
                (0.0, 0.0),
                Some(name),
                None,
            ));
        }
        database
            .write(
                &BTreeSet::from([uuid.to_string()]),
                &BTreeMap::from([(uuid.to_string(), homes)]),
            )
            .expect("the rows are written");

        let inserts: Vec<String> = statements(&receiver)
            .into_iter()
            .filter(|sql| sql.starts_with("INSERT"))
            .collect();
        assert!(inserts.len() >= 2, "1.2 MB of values needs more than one");
        for insert in &inserts {
            assert!(
                insert.len() <= INSERT_BYTES + 61_000,
                "a statement stays near the limit: {} bytes",
                insert.len()
            );
        }
    }

    #[test]
    fn a_table_name_that_is_not_a_name_is_refused() {
        let error = identifier("homes; DROP TABLE players").expect_err("the name is refused");
        assert!(matches!(error, Error::Protocol(_)));
        assert_eq!(
            identifier("modernhome_homes").expect("a name is kept"),
            "modernhome_homes"
        );
    }

    #[test]
    fn transactional_storage_requires_exactly_one_innodb_table() {
        assert!(require_innodb(&[vec![Some("InnoDB".into())]]).is_ok());
        assert!(require_innodb(&[vec![Some("innodb".into())]]).is_ok());
        for rows in [
            vec![],
            vec![vec![Some("MyISAM".into())]],
            vec![vec![None]],
            vec![vec![Some("InnoDB".into())], vec![Some("InnoDB".into())]],
        ] {
            assert!(require_innodb(&rows).is_err());
        }
    }
}
