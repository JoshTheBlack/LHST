//! One small storage layer over SQLite, MySQL, MariaDB and PostgreSQL.
//!
//! Every statement is a string literal with `?` placeholders. Values are always bound, never
//! formatted into the SQL. Only text and 64-bit integers are used, because those behave the same
//! on every engine; images are stored as base64 text for the same reason.

use crate::error::{Fail, Res};
use serde::{Serialize, de::DeserializeOwned};
use sqlx::{
    Any, AnyPool, AssertSqlSafe, Row,
    any::{AnyPoolOptions, AnyRow},
};
use std::time::Duration;

#[derive(Clone)]
pub struct Db {
    pool: AnyPool,
    postgres: bool,
    pub engine: &'static str,
}

#[derive(Clone)]
pub enum Val {
    S(String),
    I(i64),
}

impl From<&str> for Val {
    fn from(v: &str) -> Self {
        Val::S(v.into())
    }
}
impl From<&String> for Val {
    fn from(v: &String) -> Self {
        Val::S(v.clone())
    }
}
impl From<String> for Val {
    fn from(v: String) -> Self {
        Val::S(v)
    }
}
impl From<i64> for Val {
    fn from(v: i64) -> Self {
        Val::I(v)
    }
}

#[macro_export]
macro_rules! vals {
    ($($v:expr),* $(,)?) => { &[$($crate::db::Val::from($v)),*] };
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// Indexed text. 191 characters is the longest that fits every MySQL index format.
    Key,
    Text,
    Int,
}
use Kind::*;

type Table = (&'static str, &'static [(&'static str, Kind)], &'static str);

/// Both the schema and the list of what to copy when moving to another database.
const TABLES: &[Table] = &[
    ("settings", &[("name", Key), ("value", Text)], "PRIMARY KEY (name)"),
    (
        "users",
        &[("id", Key), ("email", Key), ("name", Key), ("role", Key), ("ident", Key), ("created", Int), ("confirmed", Int)],
        "PRIMARY KEY (id), UNIQUE (email), UNIQUE (ident)",
    ),
    ("sessions", &[("id", Key), ("user_id", Key), ("ident", Key), ("sid", Key), ("csrf", Key), ("tokens", Text), ("checked", Int), ("expires", Int)], "PRIMARY KEY (id)"),
    (
        "api_keys",
        &[("id", Key), ("user_id", Key), ("name", Key), ("hash", Key), ("created", Int), ("expires", Int), ("used", Int), ("access", Key)],
        "PRIMARY KEY (id), UNIQUE (hash)",
    ),
    (
        "webhooks",
        &[("id", Key), ("name", Key), ("hash", Key), ("made_by", Key), ("may", Text), ("paused", Int), ("created", Int), ("used", Int)],
        "PRIMARY KEY (id), UNIQUE (hash)",
    ),
    ("requests", &[("id", Key), ("created", Int), ("dismissed", Int), ("looked", Int), ("data", Text)], "PRIMARY KEY (id)"),
    ("trackers", &[("id", Key), ("name", Key), ("data_source", Key), ("year", Int), ("main", Int)], "PRIMARY KEY (id), UNIQUE (data_source)"),
    ("entries", &[("id", Key), ("data_source", Key), ("item", Key), ("page_id", Key), ("user_id", Key), ("created", Int)], "PRIMARY KEY (id)"),
    ("logos", &[("platform", Key), ("kind", Key), ("png", Text)], "PRIMARY KEY (platform)"),
    ("invites", &[("user_id", Key), ("remote", Text), ("expires", Int)], "PRIMARY KEY (user_id)"),
    ("title_fields", &[("name", Key), ("label", Key), ("kind", Key), ("options", Text), ("shown", Int), ("place", Int)], "PRIMARY KEY (name)"),
    ("title_views", &[("id", Key), ("name", Key), ("kind", Key), ("place", Int), ("setup", Text)], "PRIMARY KEY (id)"),
    (
        "titles",
        &[
            ("id", Key),
            ("source", Key),
            ("item", Key),
            ("data", Text),
            ("facts", Text),
            ("episodes", Text),
            ("cover", Text),
            ("icon", Text),
            ("videos", Text),
            ("notes", Text),
            ("by_hand", Text),
            ("seen", Text),
            ("updates", Text),
            ("ignored", Text),
            ("created", Int),
            ("checked", Int),
            ("removed", Int),
            ("poster", Key),
            ("run", Key),
        ],
        "PRIMARY KEY (id)",
    ),
    (
        "notion_pages",
        &[("title", Key), ("page", Key), ("source", Key), ("ours", Text), ("theirs", Text), ("gone", Int), ("edited", Key), ("looked", Int), ("problem", Text), ("tried", Int)],
        "PRIMARY KEY (title)",
    ),
    (
        "outgoing",
        &[
            ("id", Key),
            ("name", Key),
            ("url", Text),
            ("events", Text),
            ("messages", Text),
            ("paused", Int),
            ("made_by", Key),
            ("created", Int),
            ("used", Int),
            ("problem", Text),
            ("weekly", Key),
            ("due", Key),
            ("look", Key),
            ("titles", Key),
        ],
        "PRIMARY KEY (id)",
    ),
    ("outbox", &[("id", Key), ("hook", Key), ("event", Key), ("about", Key), ("due", Int), ("tries", Int), ("created", Int)], "PRIMARY KEY (id)"),
    ("pictures", &[("id", Key), ("mime", Key), ("place", Key), ("data", Text), ("size", Int), ("created", Int)], "PRIMARY KEY (id)"),
    ("video_names", &[("id", Key), ("name", Text), ("channel", Text), ("gone", Int), ("asked", Int)], "PRIMARY KEY (id)"),
    ("activity", &[("id", Key), ("happened", Int), ("who", Key), ("what", Text)], "PRIMARY KEY (id)"),
    // The values an action changed, for those that changed any. A table of its own, because MySQL can't add a long column to one that has rows.
    ("activity_changes", &[("id", Key), ("happened", Int), ("data", Text)], "PRIMARY KEY (id)"),
];

/// Columns that databases made by earlier versions don't have yet, with the value for existing rows.
/// Keys made before access levels existed get the lesser one.
const ADDED: &[(&str, &str, &str)] = &[
    ("api_keys", "access", "standard"),
    ("titles", "poster", ""),
    ("titles", "run", ""),
    ("outgoing", "weekly", ""),
    ("outgoing", "due", "0"),
    ("outgoing", "look", "card"),
    ("outgoing", "titles", "all"),
];

fn bind<'q>(mut q: sqlx::query::Query<'q, Any, sqlx::any::AnyArguments>, args: &[Val]) -> sqlx::query::Query<'q, Any, sqlx::any::AnyArguments> {
    for a in args {
        q = match a {
            Val::S(s) => q.bind(s.clone()),
            Val::I(i) => q.bind(*i),
        };
    }
    q
}

pub fn text(row: &AnyRow, column: &str) -> String {
    row.try_get(column).unwrap_or_default()
}

pub fn int(row: &AnyRow, column: &str) -> i64 {
    row.try_get(column).unwrap_or_default()
}

/// A list or a set of values, as it goes into a text column.
pub fn json<T: Serialize + ?Sized>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// The other way around. A column that was never filled in counts as an empty list.
pub fn parsed<T: DeserializeOwned + Default>(v: &str) -> T {
    serde_json::from_str(v).unwrap_or_default()
}

impl Db {
    pub async fn connect(url: &str) -> Res<Self> {
        let engine = match url.split(':').next().unwrap_or_default() {
            "sqlite" => "SQLite",
            "mysql" | "mariadb" => "MySQL / MariaDB",
            "postgres" | "postgresql" => "PostgreSQL",
            _ => return Err(Fail::bad("The database address must start with mysql://, mariadb:// or postgres://.")),
        };
        let sqlite = engine == "SQLite";
        let pool = AnyPoolOptions::new()
            // SQLite allows one writer, so a single connection avoids "database is locked" errors.
            .max_connections(if sqlite { 1 } else { 4 })
            .min_connections(0)
            .idle_timeout((!sqlite).then_some(Duration::from_secs(120)))
            .acquire_timeout(Duration::from_secs(10))
            .connect(url)
            .await
            // The driver's message can include the address with its password, so only the kind is kept.
            .map_err(|e| {
                Fail::service("Could not connect to the database. Check the address, username and password.").detail(match e {
                    sqlx::Error::PoolTimedOut => "timed out".to_string(),
                    sqlx::Error::Database(d) => format!("refused, code {}", d.code().unwrap_or_default()),
                    sqlx::Error::Tls(_) => "TLS failed".into(),
                    _ => "connection failed".into(),
                })
            })?;
        let db = Self { pool, postgres: engine == "PostgreSQL", engine };
        db.create_tables().await?;
        Ok(db)
    }

    async fn create_tables(&self) -> Res<()> {
        for (name, columns, keys) in TABLES {
            let columns: Vec<_> = columns
                .iter()
                .map(|(c, k)| {
                    let kind = match k {
                        Key => "VARCHAR(191)",
                        Int => "BIGINT",
                        // MySQL's TEXT stops at 64 KB, which is too small for a logo.
                        Text if self.engine.starts_with("MySQL") => "LONGTEXT",
                        Text => "TEXT",
                    };
                    format!("{c} {kind} NOT NULL")
                })
                .collect();
            let sql = format!("CREATE TABLE IF NOT EXISTS {name} ({}, {keys})", columns.join(", "));
            sqlx::query(AssertSqlSafe(sql)).execute(&self.pool).await?;
        }
        for (table, column, value) in ADDED {
            // Asking for the column is the one check that works the same on every engine.
            if sqlx::query(AssertSqlSafe(format!("SELECT {column} FROM {table} WHERE 1 = 0"))).fetch_all(&self.pool).await.is_err() {
                sqlx::query(AssertSqlSafe(format!("ALTER TABLE {table} ADD COLUMN {column} VARCHAR(191) NOT NULL DEFAULT '{value}'"))).execute(&self.pool).await?;
            }
        }
        Ok(())
    }

    /// PostgreSQL numbers its placeholders; the other engines use `?`.
    fn sql(&self, sql: &str) -> String {
        if !self.postgres {
            return sql.into();
        }
        let mut n = 0;
        sql.chars().fold(String::with_capacity(sql.len() + 8), |mut out, c| {
            if c == '?' {
                n += 1;
                out.push_str(&format!("${n}"));
            } else {
                out.push(c);
            }
            out
        })
    }

    pub async fn rows(&self, sql: &'static str, args: &[Val]) -> Res<Vec<AnyRow>> {
        Ok(bind(sqlx::query(AssertSqlSafe(self.sql(sql))), args).fetch_all(&self.pool).await?)
    }

    pub async fn row(&self, sql: &'static str, args: &[Val]) -> Res<Option<AnyRow>> {
        Ok(self.rows(sql, args).await?.into_iter().next())
    }

    pub async fn run(&self, sql: &'static str, args: &[Val]) -> Res<u64> {
        Ok(bind(sqlx::query(AssertSqlSafe(self.sql(sql))), args).execute(&self.pool).await?.rows_affected())
    }

    /// True when a row was inserted, false when its key was already taken.
    pub async fn claim(&self, sql: &'static str, args: &[Val]) -> Res<bool> {
        match bind(sqlx::query(AssertSqlSafe(self.sql(sql))), args).execute(&self.pool).await {
            Ok(_) => Ok(true),
            Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Saves a row, whether or not it is there already. Both statements take the same values, with the row's key last.
    /// Each is a single step, so there is never a moment in which the row is gone.
    pub async fn put(&self, update: &'static str, insert: &'static str, args: &[Val]) -> Res<()> {
        // MySQL counts only rows that actually changed, so zero can also mean "already exactly like this". The insert is then refused, which does no harm.
        if self.run(update, args).await? == 0 {
            self.claim(insert, args).await?;
        }
        Ok(())
    }

    /// Swaps a table's contents for new ones, or leaves it alone if anything goes wrong.
    pub async fn replace(&self, clear: &'static str, insert: &'static str, rows: &[Vec<Val>]) -> Res<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(AssertSqlSafe(clear)).execute(&mut *tx).await?;
        for r in rows {
            bind(sqlx::query(AssertSqlSafe(self.sql(insert))), r).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }

    pub async fn copy_to(&self, target: &Db) -> Res<u64> {
        if target.row("SELECT id FROM users", &[]).await?.is_some() {
            return Err(Fail::bad("That database already holds data from this app. Use an empty one."));
        }
        let mut copied = 0;
        // One transaction, so a failure part-way leaves the new database empty and reusable.
        let mut tx = target.pool.begin().await?;
        for (name, columns, _) in TABLES {
            let names: Vec<_> = columns.iter().map(|c| c.0).collect();
            // Every table's first column is its key. Rows are read one at a time, because pictures together can be larger than the app's memory.
            let key = names[0];
            let keys = sqlx::query(AssertSqlSafe(format!("SELECT {key} FROM {name}"))).fetch_all(&self.pool).await?;
            let find = self.sql(&format!("SELECT {} FROM {name} WHERE {key} = ?", names.join(", ")));
            let insert = target.sql(&format!("INSERT INTO {name} ({}) VALUES ({})", names.join(", "), vec!["?"; names.len()].join(", ")));
            for k in keys {
                let Some(r) = sqlx::query(AssertSqlSafe(find.clone())).bind(text(&k, key)).fetch_optional(&self.pool).await? else { continue };
                let args: Vec<Val> = columns.iter().map(|(c, k)| if *k == Int { Val::I(int(&r, c)) } else { Val::S(text(&r, c)) }).collect();
                bind(sqlx::query(AssertSqlSafe(insert.clone())), &args).execute(&mut *tx).await?;
                copied += 1;
            }
        }
        tx.commit().await?;
        Ok(copied)
    }
}
