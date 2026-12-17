//! [`Repo`]: the high-level API used by the TUI, the tools and (later) the FFI.

use crate::apply::{apply_op, apply_to_model};
use crate::error::{Error, Result};
use crate::hlc::{ClockState, Hlc};
use crate::ids::{DeviceId, NoteId, SessionId, TabId, TaskId};
use crate::model::{
    Author, DepInfo, DepState, Dependencies, Epoch, Member, Note, RemoteConfig, RemoteMove, Session, TabInfo,
    TabSettings, Task,
};
use crate::op::{Change, Entity, Op, Status};
use crate::position::key_between;
use crate::schema;
use crate::sync::KeyFile;
use crate::tree::Tree;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, TransactionBehavior, params};
use std::path::Path;
use std::time::Duration;
use uuid::Uuid;

type NowFn = Box<dyn Fn() -> i64 + Send>;

pub fn system_now_ms() -> i64 {
    jiff::Timestamp::now().as_millisecond()
}

/// Where to put a task among its siblings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    FirstChildOf(Option<TaskId>),
    LastChildOf(Option<TaskId>),
    Before(TaskId),
    After(TaskId),
}

pub struct Repo {
    conn: Connection,
    device: DeviceId,
    user: String,
    email: Option<String>,
    now: NowFn,
}

fn parse_id<T: std::str::FromStr>(s: &str) -> rusqlite::Result<T> {
    s.parse().map_err(|_| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, format!("bad id {s}").into())
    })
}

fn opt_id<T: std::str::FromStr>(s: Option<String>) -> rusqlite::Result<Option<T>> {
    s.map(|s| parse_id(&s)).transpose()
}

const TASK_COLS: &str = "t.id, t.tab, t.title, t.notes, t.status, t.priority, t.due, t.parent, t.position, t.deleted,
    (SELECT group_concat(tag, char(31)) FROM (SELECT tag FROM task_tag WHERE task = t.id ORDER BY tag)),
    (SELECT group_concat(blocker, ' ') FROM task_dep WHERE task = t.id), t.author_name, t.author_email";

fn id_list(s: Option<String>) -> rusqlite::Result<Vec<TaskId>> {
    let mut v: Vec<TaskId> = s
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .map(parse_id)
        .collect::<rusqlite::Result<_>>()?;
    v.sort();
    Ok(v)
}

fn task_from_row(r: &Row) -> rusqlite::Result<Task> {
    let status: String = r.get(4)?;
    let due: Option<String> = r.get(6)?;
    let tags: Option<String> = r.get(10)?;
    Ok(Task {
        id: parse_id(&r.get::<_, String>(0)?)?,
        tab: parse_id(&r.get::<_, String>(1)?)?,
        title: r.get(2)?,
        notes: r.get(3)?,
        status: Status::parse(&status).unwrap_or(Status::Todo),
        priority: r.get(5)?,
        due: due.and_then(|d| d.parse().ok()),
        parent: opt_id(r.get(7)?)?,
        position: r.get(8)?,
        deleted: r.get(9)?,
        tags: tags
            .map(|t| t.split('\u{1f}').map(str::to_owned).collect())
            .unwrap_or_default(),
        blocked_by: id_list(r.get(11)?)?,
        author: r.get::<_, Option<String>>(12)?.map(|name| Author {
            name,
            email: r.get(13).ok().flatten(),
        }),
    })
}

const SESSION_COLS: &str = "id, tab, task, device, user, start, end, note, deleted";

fn session_from_row(r: &Row) -> rusqlite::Result<Session> {
    Ok(Session {
        id: parse_id(&r.get::<_, String>(0)?)?,
        tab: parse_id(&r.get::<_, String>(1)?)?,
        task: opt_id(r.get(2)?)?,
        device: opt_id(r.get(3)?)?,
        user: r.get(4)?,
        start: r.get(5)?,
        end: r.get(6)?,
        note: r.get(7)?,
        deleted: r.get(8)?,
    })
}

const NOTE_COLS: &str = "id, tab, task, at, author_name, author_email, text, deleted";

fn note_from_row(r: &Row) -> rusqlite::Result<Note> {
    Ok(Note {
        id: parse_id(&r.get::<_, String>(0)?)?,
        tab: parse_id(&r.get::<_, String>(1)?)?,
        task: opt_id(r.get(2)?)?,
        at: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
        author: Author {
            name: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            email: r.get(5)?,
        },
        text: r.get(6)?,
        deleted: r.get(7)?,
    })
}

fn op_from_row(r: &Row) -> rusqlite::Result<Op> {
    let value: String = r.get(7)?;
    Ok(Op {
        hlc: Hlc {
            wall: r.get(0)?,
            counter: r.get(1)?,
            device: parse_id(&r.get::<_, String>(2)?)?,
        },
        seq: r.get::<_, i64>(3)? as u64,
        tab: parse_id(&r.get::<_, String>(4)?)?,
        entity: parse_id(&r.get::<_, String>(5)?)?,
        field: r.get(6)?,
        value: serde_json::from_str(&value)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e)))?,
    })
}

const OP_COLS: &str = "hlc_wall, hlc_counter, device, seq, tab, entity, field, value";

/// A local edit: `entity.field = value` in `tab`.
pub type Edit = (TabId, Uuid, Change);

/// A task that has fallen due (see [`Repo::take_due_notices`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DueNotice {
    pub task: TaskId,
    pub tab: TabId,
    pub tab_name: String,
    pub title: String,
    pub due: crate::due::Due,
}

/// An actionable task, as listed by [`Repo::ranking`].
#[derive(Clone, Debug)]
pub struct Ranked {
    pub task: Task,
    pub tab_name: String,
    /// Titles of the task's ancestors, outermost first.
    pub path: Vec<String>,
    pub score: crate::score::Score,
}

/// Result of [`Repo::move_to_tab`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Moved {
    /// The moved task's new id.
    pub id: TaskId,
    /// Tasks moved (the task and its subtasks).
    pub tasks: usize,
    /// Work sessions moved with them.
    pub sessions: usize,
}

impl Repo {
    /// Open (creating if needed) a read-write database.
    pub fn open(path: impl AsRef<Path>) -> Result<Repo> {
        if let Some(dir) = path.as_ref().parent() {
            std::fs::create_dir_all(dir)?;
        }
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Self::init(conn)
    }

    /// Open an in-memory database (tests).
    pub fn open_in_memory() -> Result<Repo> {
        Self::init(Connection::open_in_memory()?)
    }

    /// Open an existing database read-only: fast path for tools. A database
    /// with an older schema is first migrated (once) through a normal open.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Repo> {
        let path = path.as_ref();
        let mut conn =
            Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version < schema::SCHEMA_VERSION {
            drop(conn);
            drop(Self::open(path)?);
            conn =
                Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
            conn.busy_timeout(Duration::from_secs(5))?;
        }
        let (device, user, email) = conn
            .query_row("SELECT id, user, email FROM device", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
            .ok_or_else(|| Error::NotFound("device row (empty database?)".into()))?;
        Ok(Repo {
            device: parse_id(&device)?,
            user,
            email,
            conn,
            now: Box::new(system_now_ms),
        })
    }

    fn init(mut conn: Connection) -> Result<Repo> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "foreign_keys", false)?;
        let needs_rebuild = schema::migrate(&mut conn)?;
        let existing: Option<(String, String, Option<String>)> = conn
            .query_row("SELECT id, user, email FROM device", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?;
        let (device, user, email) = match existing {
            Some((id, user, email)) => (parse_id(&id)?, user, email),
            None => {
                let id = DeviceId::new();
                let user = default_user();
                conn.execute(
                    "INSERT INTO device(id, user, hlc_wall, hlc_counter) VALUES (?1, ?2, 0, 0)",
                    params![id.to_string(), user],
                )?;
                (id, user, None)
            }
        };
        let mut repo = Repo {
            conn,
            device,
            user,
            email,
            now: Box::new(system_now_ms),
        };
        if needs_rebuild {
            repo.rebuild()?;
        }
        Ok(repo)
    }

    pub fn device(&self) -> DeviceId {
        self.device
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    pub fn set_user(&mut self, user: &str) -> Result<()> {
        self.conn.execute("UPDATE device SET user = ?1", params![user])?;
        self.user = user.to_owned();
        Ok(())
    }

    /// This user's email, recorded on the tasks they create.
    pub fn email(&self) -> Option<&str> {
        self.email.as_deref()
    }

    pub fn set_email(&mut self, email: Option<&str>) -> Result<()> {
        let email = email.map(str::trim).filter(|e| !e.is_empty());
        self.conn.execute("UPDATE device SET email = ?1", params![email])?;
        self.email = email.map(str::to_owned);
        Ok(())
    }

    /// The author recorded on new tasks.
    pub fn author(&self) -> Author {
        Author {
            name: self.user.clone(),
            email: self.email.clone(),
        }
    }

    /// Replace the time source (tests).
    pub fn set_now(&mut self, now: impl Fn() -> i64 + Send + 'static) {
        self.now = Box::new(now);
    }

    pub fn now_ms(&self) -> i64 {
        (self.now)()
    }

    /// Changes whenever another connection (process, sync thread) commits to the
    /// database: cheap way to know when to refresh.
    /// Rows written through this connection so far: changes when this
    /// process edits (unlike [`Repo::data_version`]).
    pub fn local_changes(&self) -> u64 {
        self.conn.total_changes()
    }

    pub fn data_version(&self) -> Result<i64> {
        Ok(self.conn.pragma_query_value(None, "data_version", |r| r.get(0))?)
    }

    // ---------------------------------------------------------------- writes

    /// Record local edits atomically: stamps each with the clock, logs and applies it.
    /// Marking a task done also stops this device's work on it (or on one of
    /// its subtasks).
    pub fn commit(&mut self, edits: Vec<Edit>) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let edits = self.stop_work_on_done(edits)?;
        let now = (self.now)();
        let device = self.device;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut clock = read_clock(&tx)?;
        let mut seqs: std::collections::HashMap<TabId, u64> = Default::default();
        for (tab, entity, change) in edits {
            let seq = match seqs.get_mut(&tab) {
                Some(s) => s,
                None => {
                    let next: Option<i64> = tx
                        .query_row(
                            "SELECT next_seq FROM tab_seq WHERE tab = ?1",
                            params![tab.to_string()],
                            |r| r.get(0),
                        )
                        .optional()?;
                    seqs.entry(tab).or_insert(next.unwrap_or(1) as u64)
                }
            };
            let op = Op {
                hlc: clock.tick(now, device),
                seq: *seq,
                tab,
                entity,
                field: change.field(),
                value: change.value(),
            };
            *seq += 1;
            apply_op(&tx, &op, false)?;
        }
        for (tab, next) in seqs {
            tx.execute(
                "INSERT INTO tab_seq(tab, next_seq) VALUES (?1, ?2) ON CONFLICT(tab) DO UPDATE SET next_seq = ?2",
                params![tab.to_string(), next as i64],
            )?;
        }
        tx.execute(
            "UPDATE device SET hlc_wall = ?1, hlc_counter = ?2",
            params![clock.wall, clock.counter],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// `edits`, plus the end of this device's running sessions on the tasks
    /// they mark done (and on their subtasks).
    fn stop_work_on_done(&self, mut edits: Vec<Edit>) -> Result<Vec<Edit>> {
        let done: Vec<(TabId, TaskId)> = edits
            .iter()
            .filter(|(_, _, c)| matches!(c, Change::TaskStatus(Status::Done)))
            .map(|(tab, e, _)| (*tab, TaskId(*e)))
            .collect();
        if done.is_empty() {
            return Ok(edits);
        }
        let open = self.open_sessions_of_device()?;
        if open.is_empty() {
            return Ok(edits);
        }
        let mut stopped: Vec<TaskId> = vec![];
        let mut trees: std::collections::HashMap<TabId, Tree> = Default::default();
        for (tab, task) in done {
            stopped.push(task);
            let tree = match trees.entry(tab) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => e.insert(self.structure(tab)?),
            };
            stopped.extend(tree.descendants(task));
        }
        let now = self.now_ms();
        for s in open {
            let ending = edits
                .iter()
                .any(|(_, e, c)| *e == s.id.0 && matches!(c, Change::SessionEnd(_)));
            if !ending && s.task.is_some_and(|t| stopped.contains(&t)) {
                edits.push((s.tab, s.id.0, Change::SessionEnd(Some(now))));
            }
        }
        Ok(edits)
    }

    fn edit1(&mut self, tab: TabId, entity: impl Entity, change: Change) -> Result<()> {
        self.commit(vec![(tab, entity.uuid(), change)])
    }

    pub fn create_tab(&mut self, name: &str) -> Result<TabId> {
        let id = TabId::new();
        self.edit1(id, id, Change::TabName(name.to_owned()))?;
        Ok(id)
    }

    pub fn rename_tab(&mut self, tab: TabId, name: &str) -> Result<()> {
        self.edit1(tab, tab, Change::TabName(name.to_owned()))
    }

    pub fn delete_tab(&mut self, tab: TabId) -> Result<()> {
        self.edit1(tab, tab, Change::TabDeleted(true))
    }

    /// Register a tab known only by id (joining a shared tab); its content comes from sync.
    pub fn add_known_tab(&mut self, tab: TabId) -> Result<()> {
        self.conn
            .execute("INSERT OR IGNORE INTO tab(id) VALUES (?1)", params![tab.to_string()])?;
        Ok(())
    }

    pub fn set_remote(&mut self, tab: TabId, remote: Option<&RemoteConfig>) -> Result<()> {
        let json = remote.map(serde_json::to_string).transpose()?;
        let n = self.conn.execute(
            "UPDATE tab SET remote = ?2 WHERE id = ?1",
            params![tab.to_string(), json],
        )?;
        if n == 0 {
            return Err(Error::NotFound(format!("tab {tab}")));
        }
        Ok(())
    }

    // ------------------------------------------------------------- sharing

    /// Members of a shared tab, including removed ones.
    pub fn members(&self, tab: TabId) -> Result<Vec<Member>> {
        let mut st = self.conn.prepare(
            "SELECT m.recipient, m.name, f.hlc_wall, f.hlc_counter, f.device
             FROM tab_member m JOIN field_hlc f ON f.entity = m.tab AND f.field = 'tab.member:' || m.recipient
             WHERE m.tab = ?1 ORDER BY m.name IS NULL, lower(m.name), m.recipient",
        )?;
        let rows = st.query_map(params![tab.to_string()], |r| {
            let name: Option<String> = r.get(1)?;
            Ok(Member {
                recipient: r.get(0)?,
                active: name.is_some(),
                name: name.unwrap_or_default(),
                hlc: Hlc {
                    wall: r.get(2)?,
                    counter: r.get(3)?,
                    device: parse_id(&r.get::<_, String>(4)?)?,
                },
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The tab's settings (defaults for those never set or unreadable).
    pub fn tab_settings(&self, tab: TabId) -> Result<TabSettings> {
        let mut st = self
            .conn
            .prepare_cached("SELECT name, value FROM tab_setting WHERE tab = ?1")?;
        let rows = st.query_map(params![tab.to_string()], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut settings = TabSettings::default();
        for row in rows {
            let (name, value) = row?;
            if let Ok(v) = serde_json::from_str(&value) {
                settings.apply(&name, &v);
            }
        }
        Ok(settings)
    }

    /// Set a tab setting from its text form (see [`TabSettings::parse`]), or
    /// reset it to its default (`None`).
    pub fn set_tab_setting(&mut self, tab: TabId, name: &str, value: Option<&str>) -> Result<()> {
        let value = match value {
            Some(v) => TabSettings::parse(name, v)?,
            None => {
                TabSettings::describe(name)?;
                serde_json::Value::Null
            }
        };
        self.edit1(
            tab,
            tab,
            Change::TabSetting {
                name: name.to_owned(),
                value,
            },
        )
    }

    /// Add (`Some(name)`) or remove (`None`) a member of a shared tab. Keys are
    /// distributed, and rotated after a removal, by the next sync.
    pub fn set_member(&mut self, tab: TabId, recipient: &str, name: Option<&str>) -> Result<()> {
        let recipient = crate::crypto::parse_recipient(recipient)?;
        self.edit1(
            tab,
            tab,
            Change::TabMember {
                recipient,
                name: name.map(str::to_owned),
            },
        )
    }

    /// The encryption keys of a tab this device holds.
    pub fn epochs(&self, tab: TabId) -> Result<Vec<Epoch>> {
        let mut st = self
            .conn
            .prepare("SELECT epoch, key, prev, depth FROM tab_epoch WHERE tab = ?1 ORDER BY depth, epoch")?;
        let rows = st.query_map(params![tab.to_string()], |r| {
            let key: Vec<u8> = r.get(1)?;
            Ok(Epoch {
                id: parse_id(&r.get::<_, String>(0)?)?,
                key: key.try_into().map_err(|_| {
                    rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Blob, "key size".into())
                })?,
                prev: opt_id(r.get(2)?)?,
                depth: r.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(crate) fn add_epoch(&mut self, tab: TabId, e: &Epoch) -> Result<()> {
        self.conn.execute(
            "INSERT OR IGNORE INTO tab_epoch(tab, epoch, key, prev, depth) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                tab.to_string(),
                e.id.to_string(),
                &e.key[..],
                e.prev.map(|p| p.to_string()),
                e.depth
            ],
        )?;
        Ok(())
    }

    /// The epoch new data is encrypted with: the latest one (longest chain,
    /// then highest id, so concurrent rotations agree).
    pub fn write_epoch(&self, tab: TabId) -> Result<Option<Epoch>> {
        Ok(self.epochs(tab)?.into_iter().max_by_key(|e| (e.depth, e.id)))
    }

    /// Prepare a tab for sharing: `me` (this user's public key) becomes a
    /// member and the first key is created, unless the tab already has one.
    pub fn share_tab(&mut self, tab: TabId, me: &str) -> Result<()> {
        let me = crate::crypto::parse_recipient(me)?;
        if !self.epochs(tab)?.is_empty() {
            return Ok(());
        }
        if !self.members(tab)?.iter().any(|m| m.active && m.recipient == me) {
            let user = self.user.clone();
            self.set_member(tab, &me, Some(&user))?;
        }
        self.add_epoch(
            tab,
            &Epoch {
                id: Uuid::now_v7(),
                key: crate::crypto::random_key(),
                prev: None,
                depth: 0,
            },
        )
    }

    /// Record a move of the tab to `remote` (a spec), already followed by this device.
    pub fn propose_move(&mut self, tab: TabId, remote: &str) -> Result<Uuid> {
        let m = RemoteMove {
            id: Uuid::now_v7(),
            remote: remote.to_owned(),
            by: self.user.clone(),
        };
        let id = m.id;
        self.edit1(tab, tab, Change::TabMove(m))?;
        self.mark_move_done(tab, id)?;
        Ok(id)
    }

    /// This device followed (or chose not to follow) move `id`.
    pub fn mark_move_done(&mut self, tab: TabId, id: Uuid) -> Result<()> {
        self.conn.execute(
            "UPDATE tab SET move_done = ?2 WHERE id = ?1",
            params![tab.to_string(), id.to_string()],
        )?;
        Ok(())
    }

    /// Ops of this device in `tab` with `from <= seq <= to`, in seq order.
    pub(crate) fn own_ops(&self, tab: TabId, from: u64, to: u64) -> Result<Vec<Op>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {OP_COLS} FROM op WHERE tab = ?1 AND device = ?2 AND seq BETWEEN ?3 AND ?4 ORDER BY seq"
        ))?;
        let rows = st.query_map(
            params![tab.to_string(), self.device.to_string(), from as i64, to as i64],
            op_from_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Highest seq of this device's ops in `tab` already pushed (0 if none).
    pub(crate) fn last_pushed(&self, tab: TabId) -> Result<u64> {
        let n: Option<i64> = self.conn.query_row(
            "SELECT max(seq) FROM op WHERE tab = ?1 AND device = ?2 AND pushed = 1",
            params![tab.to_string(), self.device.to_string()],
            |r| r.get(0),
        )?;
        Ok(n.unwrap_or(0) as u64)
    }

    /// Remote key files already examined, by path.
    pub(crate) fn key_files(&self, tab: TabId) -> Result<std::collections::HashMap<String, KeyFile>> {
        let mut st = self
            .conn
            .prepare("SELECT path, status, epoch, recipients, exclude FROM key_file WHERE tab = ?1")?;
        let rows = st.query_map(params![tab.to_string()], |r| {
            let path: String = r.get(0)?;
            let status: String = r.get(1)?;
            let epoch: Option<String> = r.get(2)?;
            let recipients: Option<String> = r.get(3)?;
            let exclude: Option<String> = r.get(4)?;
            Ok((path, status, epoch, recipients, exclude))
        })?;
        let mut out = std::collections::HashMap::new();
        for row in rows {
            let (path, status, epoch, recipients, exclude) = row?;
            let kf = match (status.as_str(), epoch) {
                ("valid", Some(epoch)) => KeyFile::Valid {
                    epoch: parse_id(&epoch)?,
                    recipients: serde_json::from_str(recipients.as_deref().unwrap_or("[]"))?,
                    exclude: serde_json::from_str(exclude.as_deref().unwrap_or("[]"))?,
                },
                ("foreign", _) => KeyFile::Foreign,
                _ => KeyFile::Invalid,
            };
            out.insert(path, kf);
        }
        Ok(out)
    }

    pub(crate) fn record_key_file(&mut self, tab: TabId, path: &str, kf: &KeyFile) -> Result<()> {
        let (status, epoch, recipients, exclude) = match kf {
            KeyFile::Valid {
                epoch,
                recipients,
                exclude,
            } => (
                "valid",
                Some(epoch.to_string()),
                Some(serde_json::to_string(recipients)?),
                Some(serde_json::to_string(exclude)?),
            ),
            KeyFile::Foreign => ("foreign", None, None, None),
            KeyFile::Invalid => ("invalid", None, None, None),
        };
        self.conn.execute(
            "INSERT OR REPLACE INTO key_file(tab, path, status, epoch, recipients, exclude)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![tab.to_string(), path, status, epoch, recipients, exclude],
        )?;
        Ok(())
    }

    /// Positions of the non-deleted children of `parent` (`None` = roots), sorted.
    fn sibling_positions(
        &self,
        tab: TabId,
        parent: Option<TaskId>,
        except: Option<TaskId>,
    ) -> Result<Vec<(TaskId, String)>> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, position FROM task WHERE tab = ?1 AND parent IS ?2 AND deleted = 0 AND id IS NOT ?3",
        )?;
        let rows = st.query_map(
            params![
                tab.to_string(),
                parent.map(|p| p.to_string()),
                except.map(|e| e.to_string())
            ],
            |r| Ok((parse_id::<TaskId>(&r.get::<_, String>(0)?)?, r.get::<_, String>(1)?)),
        )?;
        let mut v: Vec<(TaskId, String)> = rows.collect::<rusqlite::Result<_>>()?;
        v.sort_by(|a, b| (&a.1, a.0).cmp(&(&b.1, b.0)));
        Ok(v)
    }

    /// Compute the parent and position key for a placement.
    fn placement(&self, tab: TabId, place: Place, moving: Option<TaskId>) -> Result<(Option<TaskId>, String)> {
        Ok(match place {
            Place::FirstChildOf(p) => {
                let sib = self.sibling_positions(tab, p, moving)?;
                (p, key_between(None, sib.first().map(|s| s.1.as_str())))
            }
            Place::LastChildOf(p) => {
                let sib = self.sibling_positions(tab, p, moving)?;
                (p, key_between(sib.last().map(|s| s.1.as_str()), None))
            }
            Place::Before(t) | Place::After(t) => {
                let parent = self.task(t)?.parent;
                let sib = self.sibling_positions(tab, parent, moving)?;
                let i = sib
                    .iter()
                    .position(|s| s.0 == t)
                    .ok_or_else(|| Error::NotFound(format!("task {t}")))?;
                let pos = |j: usize| sib.get(j).map(|s| s.1.as_str());
                let (lo, hi) = if matches!(place, Place::Before(_)) {
                    (i.checked_sub(1).and_then(pos), pos(i))
                } else {
                    (pos(i), pos(i + 1))
                };
                (parent, between(lo, hi))
            }
        })
    }

    pub fn add_task(&mut self, tab: TabId, place: Place, title: &str) -> Result<TaskId> {
        let (parent, position) = self.placement(tab, place, None)?;
        let id = TaskId::new();
        let mut edits = vec![
            (tab, id.0, Change::TaskTitle(title.to_owned())),
            (tab, id.0, Change::TaskPosition(position)),
        ];
        if parent.is_some() {
            edits.push((tab, id.0, Change::TaskParent(parent)));
        }
        edits.push((tab, id.0, Change::TaskAuthor(self.author())));
        let priority = self.tab_settings(tab)?.default_priority;
        if priority != 0 {
            edits.push((tab, id.0, Change::TaskPriority(priority)));
        }
        self.commit(edits)?;
        Ok(id)
    }

    pub fn move_task(&mut self, task: TaskId, place: Place) -> Result<()> {
        let t = self.task(task)?;
        if let Place::FirstChildOf(Some(p)) | Place::LastChildOf(Some(p)) = place {
            let tree = self.structure(t.tab)?;
            if p == task || tree.ancestors(p).contains(&task) {
                return Err(Error::Invalid("cannot move a task under itself".into()));
            }
        }
        let (parent, position) = self.placement(t.tab, place, Some(task))?;
        let mut edits = vec![(t.tab, task.0, Change::TaskPosition(position))];
        if parent != t.parent {
            edits.push((t.tab, task.0, Change::TaskParent(parent)));
        }
        self.commit(edits)
    }

    /// Move `task`, with its subtasks, metadata and work log, to another tab
    /// (at `place` there). Tasks belong to their tab's op log, so this copies
    /// them into `to` under new ids and removes the originals: their
    /// sessions are deleted and recreated on the copies (same user, device,
    /// times and notes, so the time is counted once), and tasks that
    /// required a moved task now require its copy. Members of the old tab
    /// who are not in the new one no longer see it. Refused while someone
    /// else is working on one of the tasks (their running session would be
    /// taken from under them). Deleted subtasks stay behind.
    pub fn move_to_tab(&mut self, task: TaskId, to: TabId, place: Place) -> Result<Moved> {
        let root = self.task(task)?;
        let from = root.tab;
        if from == to {
            return Err(Error::Invalid("the task is already in that tab".into()));
        }
        if root.deleted {
            return Err(Error::Invalid("that task is deleted".into()));
        }
        self.tabs()?
            .iter()
            .find(|t| t.id == to)
            .ok_or_else(|| Error::NotFound(format!("tab {to}")))?;
        // The subtree, parents first, without deleted tasks.
        let all = self.tasks(from)?;
        let mut moved = vec![root];
        let mut i = 0;
        while i < moved.len() {
            let id = moved[i].id;
            moved.extend(all.iter().filter(|t| t.parent == Some(id) && !t.deleted).cloned());
            i += 1;
        }
        let ids: std::collections::HashMap<TaskId, TaskId> = moved.iter().map(|t| (t.id, TaskId::new())).collect();
        let mut notes = vec![];
        for t in &moved {
            notes.extend(self.notes_for_task(t.id)?);
        }
        let mut sessions = vec![];
        for t in &moved {
            for s in self.sessions_for_task(t.id)? {
                if s.is_open() && s.device != Some(self.device) {
                    return Err(Error::Invalid(format!(
                        "{} is working on {:?}: move it once they have stopped",
                        s.user, t.title
                    )));
                }
                sessions.push(s);
            }
        }

        let (parent, position) = self.placement(to, place, None)?;
        let mut edits: Vec<Edit> = vec![];
        for (i, t) in moved.iter().enumerate() {
            let new = ids[&t.id].0;
            let mut e = |c: Change| edits.push((to, new, c));
            e(Change::TaskTitle(t.title.clone()));
            if i == 0 {
                e(Change::TaskPosition(position.clone()));
                if parent.is_some() {
                    e(Change::TaskParent(parent));
                }
            } else {
                e(Change::TaskPosition(t.position.clone()));
                e(Change::TaskParent(t.parent.map(|p| ids[&p])));
            }
            if !t.notes.is_empty() {
                e(Change::TaskNotes(t.notes.clone()));
            }
            if t.status != Status::Todo {
                e(Change::TaskStatus(t.status));
            }
            if t.priority != 0 {
                e(Change::TaskPriority(t.priority));
            }
            if t.due.is_some() {
                e(Change::TaskDue(t.due));
            }
            for tag in &t.tags {
                e(Change::TaskTag {
                    tag: tag.clone(),
                    on: true,
                });
            }
            if let Some(a) = &t.author {
                e(Change::TaskAuthor(a.clone()));
            }
            for (blocker, tab) in self.requirements(t.id)? {
                let (blocker, tab) = match ids.get(&blocker) {
                    Some(&b) => (b, Some(to)),
                    None => (blocker, tab),
                };
                e(Change::TaskBlockedBy {
                    task: blocker,
                    tab,
                    on: true,
                });
            }
            edits.push((from, t.id.0, Change::TaskDeleted(true)));
        }
        // Tasks elsewhere that required a moved task: point them to the copy.
        for t in &moved {
            let mut st = self.conn.prepare_cached(
                "SELECT d.task, t.tab FROM task_dep d JOIN task t ON t.id = d.task WHERE d.blocker = ?1",
            )?;
            let dependents: Vec<(String, String)> = st
                .query_map(params![t.id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            for (dep, dep_tab) in dependents {
                let (dep, dep_tab): (TaskId, TabId) = (parse_id(&dep)?, parse_id(&dep_tab)?);
                if ids.contains_key(&dep) {
                    continue; // copied above
                }
                edits.push((
                    dep_tab,
                    dep.0,
                    Change::TaskBlockedBy {
                        task: t.id,
                        tab: None,
                        on: false,
                    },
                ));
                edits.push((
                    dep_tab,
                    dep.0,
                    Change::TaskBlockedBy {
                        task: ids[&t.id],
                        tab: Some(to),
                        on: true,
                    },
                ));
            }
        }
        for s in &sessions {
            let Some(task) = s.task.and_then(|t| ids.get(&t)) else {
                continue;
            };
            let new = SessionId::new().0;
            edits.push((to, new, Change::SessionTask(*task)));
            if let Some(d) = s.device {
                edits.push((to, new, Change::SessionDevice(d)));
            }
            edits.push((to, new, Change::SessionUser(s.user.clone())));
            if let Some(start) = s.start {
                edits.push((to, new, Change::SessionStart(start)));
            }
            if s.end.is_some() {
                edits.push((to, new, Change::SessionEnd(s.end)));
            }
            if !s.note.is_empty() {
                edits.push((to, new, Change::SessionNote(s.note.clone())));
            }
            edits.push((from, s.id.0, Change::SessionDeleted(true)));
        }
        for n in &notes {
            let Some(task) = n.task.and_then(|t| ids.get(&t)) else {
                continue;
            };
            let new = NoteId::new().0;
            edits.push((to, new, Change::NoteTask(*task)));
            edits.push((to, new, Change::NoteAt(n.at)));
            edits.push((to, new, Change::NoteAuthor(n.author.clone())));
            edits.push((to, new, Change::NoteText(n.text.clone())));
            edits.push((from, n.id.0, Change::NoteDeleted(true)));
        }
        self.commit(edits)?;
        Ok(Moved {
            id: ids[&task],
            tasks: moved.len(),
            sessions: sessions.len(),
        })
    }

    /// The tasks `task` requires, with their tab when known.
    fn requirements(&self, task: TaskId) -> Result<Vec<(TaskId, Option<TabId>)>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT blocker, blocker_tab FROM task_dep WHERE task = ?1")?;
        let rows: Vec<(String, Option<String>)> = st
            .query_map(params![task.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        rows.into_iter()
            .map(|(b, t)| Ok((parse_id(&b)?, t.map(|t| parse_id(&t)).transpose()?)))
            .collect()
    }

    /// Make the task a child of its previous sibling (in display order).
    pub fn indent(&mut self, task: TaskId) -> Result<bool> {
        let t = self.task(task)?;
        let tree = self.tree(t.tab)?;
        let sib = tree.children(tree.parent(task));
        let i = sib.iter().position(|&s| s == task).unwrap_or(0);
        if i == 0 {
            return Ok(false);
        }
        self.move_task(task, Place::LastChildOf(Some(sib[i - 1])))?;
        Ok(true)
    }

    /// Make the task the next sibling of its parent.
    pub fn outdent(&mut self, task: TaskId) -> Result<bool> {
        let t = self.task(task)?;
        let tree = self.structure(t.tab)?;
        match tree.parent(task) {
            None => Ok(false),
            Some(p) => {
                self.move_task(task, Place::After(p))?;
                Ok(true)
            }
        }
    }

    pub fn set_task(&mut self, task: TaskId, change: Change) -> Result<()> {
        let t = self.task(task)?;
        self.edit1(t.tab, task, change)
    }

    pub fn set_title(&mut self, task: TaskId, title: &str) -> Result<()> {
        self.set_task(task, Change::TaskTitle(title.to_owned()))
    }

    pub fn set_notes(&mut self, task: TaskId, notes: &str) -> Result<()> {
        self.set_task(task, Change::TaskNotes(notes.to_owned()))
    }

    pub fn set_status(&mut self, task: TaskId, status: Status) -> Result<()> {
        self.set_task(task, Change::TaskStatus(status))
    }

    pub fn toggle_done(&mut self, task: TaskId) -> Result<Status> {
        let t = self.task(task)?;
        let s = if t.is_done() { Status::Todo } else { Status::Done };
        self.set_status(task, s)?;
        Ok(s)
    }

    /// `priority`: from [`crate::score::PRIORITY_MIN`] to [`crate::score::PRIORITY_MAX`].
    pub fn set_priority(&mut self, task: TaskId, priority: i64) -> Result<()> {
        check_priority(priority)?;
        self.set_task(task, Change::TaskPriority(priority))
    }

    pub fn set_due(&mut self, task: TaskId, due: Option<crate::due::Due>) -> Result<()> {
        self.set_task(task, Change::TaskDue(due))
    }

    pub fn set_tag(&mut self, task: TaskId, tag: &str, on: bool) -> Result<()> {
        self.set_task(
            task,
            Change::TaskTag {
                tag: tag.to_owned(),
                on,
            },
        )
    }

    /// Make `task` require `blocker` (or remove that requirement). The
    /// blocker may be in another tab. Refuses links to itself, to its own
    /// ancestors (it could never become actionable) and links that would
    /// close a cycle.
    pub fn set_blocked_by(&mut self, task: TaskId, blocker: TaskId, on: bool) -> Result<()> {
        let edit = self.blocked_by_edit(task, blocker, on)?;
        self.commit(vec![edit])
    }

    /// The edit of [`Repo::set_blocked_by`], checked but not recorded.
    pub fn blocked_by_edit(&self, task: TaskId, blocker: TaskId, on: bool) -> Result<Edit> {
        let t = self.task(task)?;
        let mut tab = None;
        if on {
            let b = self.task(blocker)?;
            if task == blocker {
                return Err(Error::Invalid("a task cannot require itself".into()));
            }
            if t.tab == b.tab && self.structure(t.tab)?.ancestors(task).contains(&blocker) {
                return Err(Error::Invalid("a task cannot require one of its parents".into()));
            }
            if self.requires_transitively(blocker, task)? {
                return Err(Error::Invalid("that would create a dependency cycle".into()));
            }
            tab = Some(b.tab);
        }
        Ok((t.tab, task.0, Change::TaskBlockedBy { task: blocker, tab, on }))
    }

    /// Does `from` require `to`, directly or transitively (across tabs)?
    pub fn requires_transitively(&self, from: TaskId, to: TaskId) -> Result<bool> {
        Ok(self.conn.query_row(
            "WITH RECURSIVE r(id) AS (SELECT ?1 UNION SELECT d.blocker FROM task_dep d JOIN r ON d.task = r.id)
             SELECT EXISTS(SELECT 1 FROM r WHERE id = ?2)",
            params![from.to_string(), to.to_string()],
            |r| r.get(0),
        )?)
    }

    /// Whether a task is done, looking at it and its ancestors: `None` when
    /// it is unknown, deleted, or under a deleted ancestor.
    pub fn task_done(&self, id: TaskId) -> Result<Option<bool>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT status, deleted, parent FROM task WHERE id = ?1")?;
        let mut cur = Some(id.to_string());
        let mut done = false;
        for _ in 0..1000 {
            let Some(c) = cur.take() else { break };
            let row: Option<(String, bool, Option<String>)> = st
                .query_row(params![c], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .optional()?;
            match row {
                None if c == id.to_string() => return Ok(None),
                None => break, // unknown parent: shown at the root
                Some((_, true, _)) => return Ok(None),
                Some((status, false, parent)) => {
                    done |= status == "done";
                    cur = parent;
                }
            }
        }
        Ok(Some(done))
    }

    /// Record the state of blockers that live outside `tree` (other tabs).
    fn fill_external(&self, tree: &mut Tree) -> Result<()> {
        let outside: std::collections::BTreeSet<TaskId> = tree
            .iter()
            .flat_map(|t| t.blocked_by.iter().copied())
            .filter(|b| !tree.contains(*b))
            .collect();
        let mut m = std::collections::HashMap::new();
        for b in outside {
            if let Some(done) = self.task_done(b)? {
                m.insert(b, done);
            }
        }
        tree.set_external(m);
        tree.set_today(self.today());

        // Open tasks outside the tree that require tasks of the tree (other
        // tabs): their scores raise their blockers' scores.
        let Some(tab) = tree.iter().next().map(|t| t.tab) else {
            return Ok(());
        };
        let mut st = self.conn.prepare_cached(
            "SELECT d.blocker, d.task FROM task_dep d JOIN task b ON b.id = d.blocker WHERE b.tab = ?1",
        )?;
        let links: Vec<(String, String)> = st
            .query_map(params![tab.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut blocking: std::collections::HashMap<TaskId, i64> = Default::default();
        for (blocker, dependent) in links {
            let (blocker, dependent): (TaskId, TaskId) = (parse_id(&blocker)?, parse_id(&dependent)?);
            if tree.contains(blocker) && !tree.contains(dependent) {
                let s = self.total_score(dependent, &mut Default::default())?;
                *blocking.entry(blocker).or_default() += s;
            }
        }
        tree.set_external_blocking(blocking);
        Ok(())
    }

    /// Today's date in the local time zone, according to this repo's clock.
    pub fn today(&self) -> jiff::civil::Date {
        jiff::Timestamp::from_millisecond(self.now_ms())
            .map(|t| t.to_zoned_datetime(jiff::tz::TimeZone::system()).date())
            .unwrap_or_else(|_| crate::dates::today_local())
    }

    /// Total score of an open task computed from the database, following
    /// the tasks that require it across tabs (0 if done, deleted or unknown).
    fn total_score(&self, id: TaskId, seen: &mut std::collections::HashSet<TaskId>) -> Result<i64> {
        if !seen.insert(id) || self.task_done(id)? != Some(false) {
            return Ok(0);
        }
        let (priority, due): (i64, Option<String>) = self.conn.query_row(
            "SELECT priority, due FROM task WHERE id = ?1",
            params![id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let mut total = crate::score::own_score(priority, due.and_then(|d| d.parse().ok()), self.today()).total();
        let mut st = self
            .conn
            .prepare_cached("SELECT task FROM task_dep WHERE blocker = ?1")?;
        let deps: Vec<String> = st
            .query_map(params![id.to_string()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for d in deps {
            total += self.total_score(parse_id(&d)?, seen)?;
        }
        Ok(total)
    }

    /// What `task` requires and what requires it, for display.
    pub fn dependencies(&self, task: TaskId) -> Result<Dependencies> {
        let tabs: std::collections::HashMap<TabId, String> = self.tabs()?.into_iter().map(|t| (t.id, t.name)).collect();
        let info = |id: TaskId, tab: Option<TabId>| -> Result<DepInfo> {
            let known = self.task(id).ok();
            let tab = known.as_ref().map(|t| t.tab).or(tab);
            let tab_name = tab.and_then(|t| tabs.get(&t).cloned());
            let state = match (&known, self.task_done(id)?) {
                (Some(_), Some(true)) => DepState::Done,
                (Some(_), Some(false)) => DepState::Todo,
                (Some(_), None) => DepState::Deleted,
                (None, _) if tab_name.is_some() => DepState::Missing,
                (None, _) => DepState::UnknownTab,
            };
            Ok(DepInfo {
                task: id,
                tab,
                tab_name,
                title: known.map(|t| t.title),
                state,
            })
        };
        let mut st = self
            .conn
            .prepare_cached("SELECT blocker, blocker_tab FROM task_dep WHERE task = ?1 ORDER BY blocker")?;
        let reqs: Vec<(String, Option<String>)> = st
            .query_map(params![task.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut requires = vec![];
        for (b, tab) in reqs {
            requires.push(info(parse_id(&b)?, opt_id(tab)?)?);
        }
        let mut st = self
            .conn
            .prepare_cached("SELECT task FROM task_dep WHERE blocker = ?1 ORDER BY task")?;
        let ids: Vec<String> = st
            .query_map(params![task.to_string()], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut blocks = vec![];
        for id in ids {
            let d = info(parse_id(&id)?, None)?;
            if d.state != DepState::Deleted {
                blocks.push(d);
            }
        }
        Ok(Dependencies { requires, blocks })
    }

    pub fn delete_task(&mut self, task: TaskId) -> Result<()> {
        self.set_task(task, Change::TaskDeleted(true))
    }

    pub fn undelete_task(&mut self, task: TaskId) -> Result<()> {
        self.set_task(task, Change::TaskDeleted(false))
    }

    // ---------------------------------------------------- due notifications

    /// The first moment after `now` (Unix ms) when the due date of an open
    /// task passes: it turns overdue and is announced. What to sleep until.
    pub fn next_due_ms(&self, tz: &jiff::tz::TimeZone, now: i64) -> Result<Option<i64>> {
        let mut st = self.conn.prepare_cached(
            "SELECT DISTINCT t.due FROM task t JOIN tab ON tab.id = t.tab
             WHERE t.due IS NOT NULL AND t.deleted = 0 AND t.status = 'todo' AND tab.deleted = 0",
        )?;
        let dues = st.query_map([], |r| r.get::<_, String>(0))?;
        let mut next: Option<i64> = None;
        for due in dues {
            let moment = due?.parse::<crate::due::Due>().ok().and_then(|d| d.moment_ms(tz));
            if let Some(m) = moment.filter(|m| *m > now) {
                next = Some(next.map_or(m, |n| n.min(m)));
            }
        }
        Ok(next)
    }

    /// Open tasks (all tabs) that have fallen due (in `tz`) and were not
    /// announced yet, oldest due first; they are marked as announced, so
    /// each due date is returned once, even to several processes sharing
    /// the database. Tasks under a deleted or done parent are skipped.
    pub fn take_due_notices(&mut self, tz: &jiff::tz::TimeZone) -> Result<Vec<DueNotice>> {
        let now = self.now_ms();
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows: Vec<(String, String, String, String, Option<String>, String)> = {
            let mut st = tx.prepare(
                "SELECT t.id, t.tab, t.title, t.due, t.parent, tab.name FROM task t JOIN tab ON tab.id = t.tab
                 WHERE t.due IS NOT NULL AND t.deleted = 0 AND t.status = 'todo' AND tab.deleted = 0
                   AND NOT EXISTS (SELECT 1 FROM due_notified n WHERE n.task = t.id AND n.due = t.due)",
            )?;
            st.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
            })?
            .collect::<rusqlite::Result<_>>()?
        };
        let mut out = vec![];
        for (id, tab, title, due_text, parent, tab_name) in rows {
            let Ok(due) = due_text.parse::<crate::due::Due>() else {
                continue;
            };
            if due.moment_ms(tz).is_none_or(|m| m > now) {
                continue;
            }
            // under a deleted or done parent?
            let mut p = parent;
            let mut hidden = false;
            for _ in 0..1000 {
                let Some(pid) = p else { break };
                let row: Option<(bool, String, Option<String>)> = tx
                    .query_row(
                        "SELECT deleted, status, parent FROM task WHERE id = ?1",
                        params![pid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                match row {
                    Some((deleted, status, next)) if !deleted && status == "todo" => p = next,
                    Some(_) => {
                        hidden = true;
                        break;
                    }
                    None => break,
                }
            }
            tx.execute(
                "INSERT INTO due_notified(task, due) VALUES (?1, ?2) ON CONFLICT(task) DO UPDATE SET due = ?2",
                params![id, due_text],
            )?;
            if !hidden {
                out.push(DueNotice {
                    task: parse_id(&id)?,
                    tab: parse_id(&tab)?,
                    tab_name,
                    title,
                    due,
                });
            }
        }
        tx.commit()?;
        out.sort_by_key(|n| n.due);
        Ok(out)
    }

    // ------------------------------------------------------------- work log

    /// The open session of this device, if any.
    pub fn active_session(&self) -> Result<Option<Session>> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {SESSION_COLS} FROM session WHERE device = ?1 AND end IS NULL AND deleted = 0
                     ORDER BY start DESC LIMIT 1"
                ),
                params![self.device.to_string()],
                session_from_row,
            )
            .optional()?)
    }

    fn open_sessions_of_device(&self) -> Result<Vec<Session>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM session WHERE device = ?1 AND end IS NULL AND deleted = 0"
        ))?;
        let rows = st.query_map(params![self.device.to_string()], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Start working on `task`, closing any other open session of this device.
    /// No-op if already working on it. Returns the active session id.
    pub fn start_work(&mut self, task: TaskId) -> Result<SessionId> {
        self.start_work_impl(task, self.now_ms())
    }

    /// Like [`Repo::start_work`], from `at` (Unix ms, not in the future): the
    /// other sessions running on this device end at `at` ("I switched to
    /// this at 14:00"). Already working on `task`: nothing changes.
    pub fn start_work_at(&mut self, task: TaskId, at: i64) -> Result<SessionId> {
        self.check_work_time(at)?;
        if self.open_sessions_of_device()?.is_empty()
            && let Some(end) = self.last_work_end()?
            && at < end
        {
            return Err(Error::Invalid("that is before the end of the last session".into()));
        }
        self.start_work_impl(task, at)
    }

    fn start_work_impl(&mut self, task: TaskId, now: i64) -> Result<SessionId> {
        let t = self.task(task)?;
        let mut edits = vec![];
        let mut current = None;
        for s in self.open_sessions_of_device()? {
            if s.task == Some(task) && current.is_none() {
                current = Some(s.id);
            } else {
                edits.push((s.tab, s.id.0, Change::SessionEnd(Some(now))));
            }
        }
        let id = match current {
            Some(id) => id,
            None => {
                let id = SessionId::new();
                edits.extend([
                    (t.tab, id.0, Change::SessionTask(task)),
                    (t.tab, id.0, Change::SessionDevice(self.device)),
                    (t.tab, id.0, Change::SessionUser(self.user.clone())),
                    (t.tab, id.0, Change::SessionStart(now)),
                ]);
                id
            }
        };
        self.commit(edits)?;
        Ok(id)
    }

    /// Stop all open sessions of this device. Returns the stopped sessions.
    pub fn stop_work(&mut self) -> Result<Vec<SessionId>> {
        self.stop_work_impl(self.now_ms())
    }

    /// Like [`Repo::stop_work`], at `at` (Unix ms, not in the future).
    pub fn stop_work_at(&mut self, at: i64) -> Result<Vec<SessionId>> {
        self.check_work_time(at)?;
        self.stop_work_impl(at)
    }

    fn stop_work_impl(&mut self, now: i64) -> Result<Vec<SessionId>> {
        let open = self.open_sessions_of_device()?;
        let ids = open.iter().map(|s| s.id).collect();
        self.commit(
            open.into_iter()
                .map(|s| (s.tab, s.id.0, Change::SessionEnd(Some(now))))
                .collect(),
        )?;
        Ok(ids)
    }

    /// When this device's last finished session ended (Unix ms).
    pub fn last_work_end(&self) -> Result<Option<i64>> {
        Ok(self.conn.query_row(
            "SELECT max(end) FROM session WHERE device = ?1 AND deleted = 0",
            params![self.device.to_string()],
            |r| r.get(0),
        )?)
    }

    /// `at` as the end of the running sessions: not in the future, not before
    /// any of them started.
    fn check_work_time(&self, at: i64) -> Result<()> {
        if at > self.now_ms() {
            return Err(Error::Invalid("that time is in the future".into()));
        }
        if self
            .open_sessions_of_device()?
            .iter()
            .any(|s| s.start.is_some_and(|st| at < st))
        {
            return Err(Error::Invalid("that is before the running session started".into()));
        }
        Ok(())
    }

    /// Start working on `task` unless already doing so, in which case stop.
    /// Returns true if work is now running.
    pub fn toggle_work(&mut self, task: TaskId) -> Result<bool> {
        match self.active_session()? {
            Some(s) if s.task == Some(task) => {
                self.stop_work()?;
                Ok(false)
            }
            _ => {
                self.start_work(task)?;
                Ok(true)
            }
        }
    }

    pub fn set_session_note(&mut self, session: SessionId, note: &str) -> Result<()> {
        let s = self.session(session)?;
        self.edit1(s.tab, session, Change::SessionNote(note.to_owned()))
    }

    /// Log time spent on `task` after the fact: a finished session of this
    /// device, from `start` to `end` (Unix ms, not in the future).
    pub fn add_session(&mut self, task: TaskId, start: i64, end: i64) -> Result<SessionId> {
        Self::check_span(start, Some(end), self.now_ms())?;
        let t = self.task(task)?;
        let id = SessionId::new();
        self.commit(vec![
            (t.tab, id.0, Change::SessionTask(task)),
            (t.tab, id.0, Change::SessionDevice(self.device)),
            (t.tab, id.0, Change::SessionUser(self.user.clone())),
            (t.tab, id.0, Change::SessionStart(start)),
            (t.tab, id.0, Change::SessionEnd(Some(end))),
        ])?;
        Ok(id)
    }

    /// Correct a session's times. Only a running session can stay without
    /// an end (`end: None`); giving it one stops it.
    pub fn set_session_span(&mut self, id: SessionId, start: i64, end: Option<i64>) -> Result<()> {
        let s = self.session(id)?;
        if end.is_none() && s.end.is_some() {
            return Err(Error::Invalid("only the running session can have no end".into()));
        }
        Self::check_span(start, end, self.now_ms())?;
        let mut edits = vec![];
        if s.start != Some(start) {
            edits.push((s.tab, id.0, Change::SessionStart(start)));
        }
        if s.end != end {
            edits.push((s.tab, id.0, Change::SessionEnd(end)));
        }
        self.commit(edits)
    }

    pub fn delete_session(&mut self, id: SessionId) -> Result<()> {
        let s = self.session(id)?;
        self.edit1(s.tab, id, Change::SessionDeleted(true))
    }

    fn check_span(start: i64, end: Option<i64>, now: i64) -> Result<()> {
        if end.is_some_and(|e| e <= start) {
            return Err(Error::Invalid("the session ends before it starts".into()));
        }
        if start > now || end.is_some_and(|e| e > now) {
            return Err(Error::Invalid("that is in the future".into()));
        }
        Ok(())
    }

    /// Add a dated note to `task` (a status update), by this user, now.
    pub fn add_note(&mut self, task: TaskId, text: &str) -> Result<NoteId> {
        let text = text.trim();
        if text.is_empty() {
            return Err(Error::Invalid("empty note".into()));
        }
        let t = self.task(task)?;
        if t.deleted {
            return Err(Error::Invalid("that task is deleted".into()));
        }
        let id = NoteId::new();
        let now = self.now_ms();
        self.commit(vec![
            (t.tab, id.0, Change::NoteTask(task)),
            (t.tab, id.0, Change::NoteAt(now)),
            (t.tab, id.0, Change::NoteAuthor(self.author())),
            (t.tab, id.0, Change::NoteText(text.to_owned())),
        ])?;
        Ok(id)
    }

    /// Change a note's text (empty: delete it).
    pub fn set_note_text(&mut self, id: NoteId, text: &str) -> Result<()> {
        self.set_note_texts(&[(id, text.to_owned())])
    }

    /// Several [`Repo::set_note_text`] at once: all of them, or none.
    pub fn set_note_texts(&mut self, changes: &[(NoteId, String)]) -> Result<()> {
        let mut edits = vec![];
        for (id, text) in changes {
            let n = self.note(*id)?;
            let text = text.trim();
            if text.is_empty() {
                edits.push((n.tab, id.0, Change::NoteDeleted(true)));
            } else if text != n.text {
                edits.push((n.tab, id.0, Change::NoteText(text.to_owned())));
            }
        }
        self.commit(edits)
    }

    pub fn delete_note(&mut self, id: NoteId) -> Result<()> {
        let n = self.note(id)?;
        self.edit1(n.tab, id, Change::NoteDeleted(true))
    }

    pub fn note(&self, id: NoteId) -> Result<Note> {
        self.conn
            .query_row(
                &format!("SELECT {NOTE_COLS} FROM note WHERE id = ?1"),
                params![id.to_string()],
                note_from_row,
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("note {id}")))
    }

    /// Number of notes per task of `tab` (tasks without notes left out).
    pub fn note_counts(&self, tab: TabId) -> Result<std::collections::HashMap<TaskId, u32>> {
        let mut st = self.conn.prepare_cached(
            "SELECT task, count(*) FROM note WHERE tab = ?1 AND deleted = 0 AND task IS NOT NULL GROUP BY task",
        )?;
        let rows = st.query_map(params![tab.to_string()], |r| {
            Ok((parse_id(&r.get::<_, String>(0)?)?, r.get(1)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Notes of a task (not deleted), most recent first.
    pub fn notes_for_task(&self, task: TaskId) -> Result<Vec<Note>> {
        let mut st = self.conn.prepare_cached(&format!(
            "SELECT {NOTE_COLS} FROM note WHERE task = ?1 AND deleted = 0 ORDER BY at DESC, id DESC"
        ))?;
        let rows = st.query_map(params![task.to_string()], note_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn session(&self, id: SessionId) -> Result<Session> {
        self.conn
            .query_row(
                &format!("SELECT {SESSION_COLS} FROM session WHERE id = ?1"),
                params![id.to_string()],
                session_from_row,
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("session {id}")))
    }

    /// Sessions of a task (not deleted), most recent first.
    pub fn sessions_for_task(&self, task: TaskId) -> Result<Vec<Session>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM session WHERE task = ?1 AND deleted = 0 ORDER BY start DESC"
        ))?;
        let rows = st.query_map(params![task.to_string()], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Open sessions of any device in a tab (who is working on what).
    pub fn open_sessions(&self, tab: TabId) -> Result<Vec<Session>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM session WHERE tab = ?1 AND end IS NULL AND deleted = 0 AND start IS NOT NULL"
        ))?;
        let rows = st.query_map(params![tab.to_string()], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Non-deleted sessions overlapping `[from, to)` (Unix ms), optionally in one tab.
    pub fn sessions_overlapping(&self, from: i64, to: i64, tab: Option<TabId>) -> Result<Vec<Session>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SESSION_COLS} FROM session
             WHERE deleted = 0 AND start IS NOT NULL AND start < ?2 AND (end IS NULL OR end > ?1)
               AND (?3 IS NULL OR tab = ?3)
             ORDER BY start"
        ))?;
        let rows = st.query_map(params![from, to, tab.map(|t| t.to_string())], session_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    // ---------------------------------------------------------------- reads

    /// Every tag in use on a live task, in any tab, sorted.
    pub fn all_tags(&self) -> Result<Vec<String>> {
        let mut st = self.conn.prepare(
            "SELECT DISTINCT tt.tag FROM task_tag tt JOIN task t ON t.id = tt.task JOIN tab ON tab.id = t.tab
             WHERE t.deleted = 0 AND tab.deleted = 0 ORDER BY tt.tag",
        )?;
        let rows = st.query_map([], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn tabs(&self) -> Result<Vec<TabInfo>> {
        let mut st = self.conn.prepare(
            "SELECT id, name, remote, move_id, move_remote, move_by, move_done
             FROM tab WHERE deleted = 0 ORDER BY id",
        )?;
        let rows = st.query_map([], |r| {
            let remote: Option<String> = r.get(2)?;
            let move_id: Option<String> = r.get(3)?;
            let done: Option<String> = r.get(6)?;
            let pending_move = match move_id {
                Some(id) if Some(&id) != done.as_ref() => Some(RemoteMove {
                    id: parse_id(&id)?,
                    remote: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                    by: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                }),
                _ => None,
            };
            Ok(TabInfo {
                id: parse_id(&r.get::<_, String>(0)?)?,
                name: r.get(1)?,
                remote: remote.and_then(|s| serde_json::from_str(&s).ok()),
                pending_move,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Find a tab by exact id, exact name, or unique case-insensitive name prefix.
    pub fn find_tab(&self, query: &str) -> Result<TabInfo> {
        let tabs = self.tabs()?;
        if let Some(t) = tabs.iter().find(|t| t.id.to_string() == query || t.name == query) {
            return Ok(t.clone());
        }
        let q = query.to_lowercase();
        let m: Vec<_> = tabs.iter().filter(|t| t.name.to_lowercase().starts_with(&q)).collect();
        match m.as_slice() {
            [t] => Ok((*t).clone()),
            [] => Err(Error::NotFound(format!("tab {query:?}"))),
            _ => Err(Error::Invalid(format!("ambiguous tab {query:?}"))),
        }
    }

    pub fn task(&self, id: TaskId) -> Result<Task> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLS} FROM task t WHERE t.id = ?1"),
                params![id.to_string()],
                task_from_row,
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("task {id}")))
    }

    /// All tasks of a tab, including deleted ones.
    pub fn tasks(&self, tab: TabId) -> Result<Vec<Task>> {
        let mut st = self
            .conn
            .prepare_cached(&format!("SELECT {TASK_COLS} FROM task t WHERE t.tab = ?1"))?;
        let rows = st.query_map(params![tab.to_string()], task_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// A tab's tree, siblings ordered by decreasing score ([`Tree::sort_by_score`]).
    pub fn tree(&self, tab: TabId) -> Result<Tree> {
        let mut tree = Tree::build(self.tasks(tab)?);
        self.fill_external(&mut tree)?;
        tree.sort_by_score();
        Ok(tree)
    }

    /// The most prioritary actionable task of a tab (see [`Tree::next_task`]).
    /// Only loads the columns the ranking needs, so it stays fast on big tabs.
    pub fn next_task(&self, tab: TabId) -> Result<Option<Task>> {
        let tree = self.structure(tab)?;
        tree.next_task().map(|id| self.task(id)).transpose()
    }

    /// The actionable tasks of all tabs ([`Tree::ranked`] for each tab),
    /// merged: by decreasing score, then earliest due date (none last), then
    /// tab order and each tab's own order.
    pub fn ranking(&self) -> Result<Vec<Ranked>> {
        let mut items = vec![];
        for (tab_idx, tab) in self.tabs()?.into_iter().enumerate() {
            let tree = self.tree(tab.id)?;
            for (rank, (id, score)) in tree.ranked().into_iter().enumerate() {
                let Some(t) = tree.get(id) else { continue };
                let mut path: Vec<String> = tree.path(id).into_iter().map(str::to_owned).collect();
                path.pop();
                let key = (std::cmp::Reverse(score.total()), t.due.is_none(), t.due, tab_idx, rank);
                items.push((
                    key,
                    Ranked {
                        task: t.clone(),
                        tab_name: tab.name.clone(),
                        path,
                        score,
                    },
                ));
            }
        }
        items.sort_by_key(|(k, _)| *k);
        Ok(items.into_iter().map(|(_, r)| r).collect())
    }

    /// The tree of a tab without titles, notes and tags (fast; for ranking and
    /// structure queries).
    pub fn structure(&self, tab: TabId) -> Result<Tree> {
        let mut st = self.conn.prepare_cached(
            "SELECT id, status, priority, due, parent, position, deleted,
                    (SELECT group_concat(blocker, ' ') FROM task_dep WHERE task = t.id)
                 FROM task t WHERE tab = ?1",
        )?;
        let rows = st.query_map(params![tab.to_string()], |r| {
            let status: String = r.get(1)?;
            let due: Option<String> = r.get(3)?;
            Ok(Task {
                id: parse_id(&r.get::<_, String>(0)?)?,
                tab,
                title: String::new(),
                notes: String::new(),
                status: Status::parse(&status).unwrap_or(Status::Todo),
                priority: r.get(2)?,
                due: due.and_then(|d| d.parse().ok()),
                parent: opt_id(r.get(4)?)?,
                position: r.get(5)?,
                deleted: r.get(6)?,
                tags: vec![],
                blocked_by: id_list(r.get(7)?)?,
                author: None,
            })
        })?;
        let mut tree = Tree::build(rows.collect::<rusqlite::Result<_>>()?);
        self.fill_external(&mut tree)?;
        Ok(tree)
    }

    // ----------------------------------------------------------------- sync

    /// This device's ops for `tab` not yet pushed, in seq order.
    pub fn unpushed_ops(&self, tab: TabId) -> Result<Vec<Op>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {OP_COLS} FROM op WHERE tab = ?1 AND pushed = 0 AND device = ?2 ORDER BY seq"
        ))?;
        let rows = st.query_map(params![tab.to_string(), self.device.to_string()], op_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn mark_pushed(&mut self, tab: TabId, up_to_seq: u64) -> Result<()> {
        self.conn.execute(
            "UPDATE op SET pushed = 1 WHERE tab = ?1 AND device = ?2 AND seq <= ?3",
            params![tab.to_string(), self.device.to_string(), up_to_seq as i64],
        )?;
        Ok(())
    }

    /// Integrate ops received from elsewhere. Returns how many were new.
    pub fn ingest(&mut self, ops: &[Op]) -> Result<usize> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut clock = read_clock(&tx)?;
        let mut new = 0;
        for op in ops {
            if apply_op(&tx, op, true)? {
                new += 1;
            }
            clock.observe(&op.hlc);
        }
        tx.execute(
            "UPDATE device SET hlc_wall = ?1, hlc_counter = ?2",
            params![clock.wall, clock.counter],
        )?;
        tx.commit()?;
        Ok(new)
    }

    pub fn cursor(&self, tab: TabId, device: DeviceId) -> Result<u64> {
        Ok(self
            .conn
            .query_row(
                "SELECT last_seq FROM remote_cursor WHERE tab = ?1 AND device = ?2",
                params![tab.to_string(), device.to_string()],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0) as u64)
    }

    pub fn set_cursor(&mut self, tab: TabId, device: DeviceId, last_seq: u64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO remote_cursor(tab, device, last_seq) VALUES (?1, ?2, ?3)
             ON CONFLICT(tab, device) DO UPDATE SET last_seq = max(last_seq, ?3)",
            params![tab.to_string(), device.to_string(), last_seq as i64],
        )?;
        Ok(())
    }

    /// All ops in HLC order (debugging, tests, rebuild).
    pub fn all_ops(&self) -> Result<Vec<Op>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {OP_COLS} FROM op ORDER BY hlc_wall, hlc_counter, device"
        ))?;
        let rows = st.query_map([], op_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Recompute the read model from the op log.
    pub fn rebuild(&mut self) -> Result<()> {
        let ops = self.all_ops()?;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "DELETE FROM field_hlc; DELETE FROM task; DELETE FROM task_tag; DELETE FROM task_dep; DELETE FROM session;
             DELETE FROM note; DELETE FROM tab_member; DELETE FROM tab_setting;
             UPDATE tab SET name = '', deleted = 0, move_id = NULL, move_remote = NULL, move_by = NULL;",
        )?;
        for op in &ops {
            apply_to_model(&tx, op)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// A canonical text dump of the read model (tests: convergence checks).
    pub fn dump_model(&self) -> Result<String> {
        let mut out = String::new();
        for (q, n) in [
            (
                "SELECT id, name, deleted, move_id, move_remote, move_by FROM tab ORDER BY id",
                6,
            ),
            (
                "SELECT id, tab, title, notes, status, priority, due, parent, position, deleted, author_name, author_email
                 FROM task ORDER BY id",
                12,
            ),
            ("SELECT task, tag FROM task_tag ORDER BY task, tag", 2),
            ("SELECT task, blocker FROM task_dep ORDER BY task, blocker", 2),
            ("SELECT tab, recipient, name FROM tab_member ORDER BY tab, recipient", 3),
            ("SELECT tab, name, value FROM tab_setting ORDER BY tab, name", 3),
            (
                "SELECT id, tab, task, device, user, start, end, note, deleted FROM session ORDER BY id",
                9,
            ),
            (
                "SELECT id, tab, task, at, author_name, author_email, text, deleted FROM note ORDER BY id",
                8,
            ),
        ] {
            let mut st = self.conn.prepare(q)?;
            let mut rows = st.query([])?;
            while let Some(r) = rows.next()? {
                let cols: Vec<String> = (0..n)
                    .map(|i| format!("{:?}", r.get_ref(i).map(|v| v.to_owned_string()).unwrap_or_default()))
                    .collect();
                out.push_str(&cols.join("|"));
                out.push('\n');
            }
            out.push_str("--\n");
        }
        Ok(out)
    }
}

trait ValueRefExt {
    fn to_owned_string(&self) -> String;
}
impl ValueRefExt for rusqlite::types::ValueRef<'_> {
    fn to_owned_string(&self) -> String {
        use rusqlite::types::ValueRef::*;
        match self {
            Null => "NULL".into(),
            Integer(i) => i.to_string(),
            Real(f) => f.to_string(),
            Text(t) | Blob(t) => String::from_utf8_lossy(t).into_owned(),
        }
    }
}

fn between(a: Option<&str>, b: Option<&str>) -> String {
    match (a, b) {
        // Concurrent inserts can produce equal keys; fall back to an open bound.
        (Some(a), Some(b)) if a >= b => key_between(Some(a), None),
        _ => key_between(a, b),
    }
}

fn read_clock(conn: &Connection) -> Result<ClockState> {
    Ok(conn.query_row("SELECT hlc_wall, hlc_counter FROM device", [], |r| {
        Ok(ClockState {
            wall: r.get(0)?,
            counter: r.get(1)?,
        })
    })?)
}

pub(crate) fn check_priority(p: i64) -> Result<()> {
    use crate::score::{PRIORITY_MAX, PRIORITY_MIN};
    if (PRIORITY_MIN..=PRIORITY_MAX).contains(&p) {
        Ok(())
    } else {
        Err(Error::Invalid(format!(
            "priority {p}: expected {PRIORITY_MIN} to {PRIORITY_MAX}"
        )))
    }
}

fn default_user() -> String {
    std::env::var("CPASFAIT_USER")
        .or_else(|_| std::env::var("USER"))
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "me".into())
}
