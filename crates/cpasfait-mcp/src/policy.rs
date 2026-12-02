//! What the agent may do: per database, a default set of tools and sets for
//! given tabs, read from a YAML file (see the README).
//!
//! ```yaml
//! aliases:
//!   journal: [readonly, add_note, start_work, stop_work]
//! databases:
//!   perso:
//!     path: ~/.local/share/cpasfait/cpasfait.db
//!     default: readonly
//!     tabs:
//!       work: fullaccess
//!       diary: journal
//!       secret: none
//! ```

use crate::tools;
use anyhow::{Context, Result, bail};
use cpasfait_core::TabInfo;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// A set of tools (bit `i` = `tools::TOOLS[i]`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tools(u32);

impl Tools {
    pub const NONE: Tools = Tools(0);

    pub fn all() -> Tools {
        Tools((1 << tools::count()) - 1)
    }

    /// The tools that only read (`list_*`, `get_*`).
    pub fn reads() -> Tools {
        Tools(
            (0..tools::count())
                .filter(|&i| tools::reads(i))
                .fold(0, |m, i| m | 1 << i),
        )
    }

    pub fn one(name: &str) -> Option<Tools> {
        tools::index(name).map(|i| Tools(1 << i))
    }

    pub fn has(self, name: &str) -> bool {
        Tools::one(name).is_some_and(|t| self.0 & t.0 != 0)
    }

    pub fn is_empty(self) -> bool {
        self.0 == 0
    }

    pub fn union(self, other: Tools) -> Tools {
        Tools(self.0 | other.0)
    }

    pub fn intersect(self, other: Tools) -> Tools {
        Tools(self.0 & other.0)
    }

    /// `full access`, `read only`, `nothing`, or the tool names.
    pub fn describe(self) -> String {
        if self == Tools::all() {
            return "full access".into();
        }
        if self == Tools::reads() {
            return "read only".into();
        }
        if self.is_empty() {
            return "nothing".into();
        }
        (0..tools::count())
            .filter(|i| self.0 & 1 << i != 0)
            .map(tools::name)
            .collect::<Vec<_>>()
            .join(", ")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Policy {
    /// For the tabs not in `tabs`.
    pub default: Tools,
    /// By tab name or id.
    pub tabs: Vec<(String, Tools)>,
}

impl Policy {
    /// Everything allowed everywhere.
    pub fn full() -> Policy {
        Policy {
            default: Tools::all(),
            tabs: vec![],
        }
    }

    /// What the agent may do in `tab`: the set given for its id, else for
    /// its name, else the default.
    pub fn for_tab(&self, tab: &TabInfo) -> Tools {
        let id = tab.id.to_string();
        let find = |key: &str| self.tabs.iter().find(|(k, _)| k == key).map(|(_, t)| *t);
        find(&id).or_else(|| find(&tab.name)).unwrap_or(self.default)
    }

    /// The tools allowed somewhere (those offered to the agent).
    pub fn offered(&self) -> Tools {
        self.tabs.iter().fold(self.default, |acc, (_, t)| acc.union(*t))
    }

    /// Never allow more than `cap`.
    pub fn cap(&mut self, cap: Tools) {
        self.default = self.default.intersect(cap);
        for (_, t) in &mut self.tabs {
            *t = t.intersect(cap);
        }
    }
}

/// The configuration file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(default)]
    aliases: BTreeMap<String, Spec>,
    databases: BTreeMap<String, DbEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DbEntry {
    /// Default: the usual database.
    path: Option<String>,
    /// Default: `readonly`.
    default: Option<Spec>,
    #[serde(default)]
    tabs: BTreeMap<String, Spec>,
}

/// A tool or alias name, or a list of them.
#[derive(Clone, Deserialize)]
#[serde(untagged)]
enum Spec {
    One(String),
    Many(Vec<String>),
}

impl Spec {
    fn names(&self) -> &[String] {
        match self {
            Spec::One(n) => std::slice::from_ref(n),
            Spec::Many(v) => v,
        }
    }
}

const BUILTIN_ALIASES: &[&str] = &["readonly", "fullaccess", "none"];

struct Resolver<'a> {
    aliases: &'a BTreeMap<String, Spec>,
}

impl Resolver<'_> {
    fn resolve(&self, spec: &Spec, stack: &mut Vec<String>) -> Result<Tools> {
        let mut out = Tools::NONE;
        for name in spec.names() {
            let name = name.trim();
            let t = match name {
                "readonly" => Tools::reads(),
                "fullaccess" => Tools::all(),
                "none" => Tools::NONE,
                _ => match (Tools::one(name), self.aliases.get(name)) {
                    (Some(t), _) => t,
                    (None, Some(alias)) => {
                        if stack.iter().any(|s| s == name) {
                            bail!("alias {name} refers to itself ({} → {name})", stack.join(" → "));
                        }
                        stack.push(name.to_owned());
                        let t = self.resolve(alias, stack)?;
                        stack.pop();
                        t
                    }
                    (None, None) => bail!(
                        "unknown tool or alias {name:?} (tools: {}; aliases: {})",
                        (0..tools::count()).map(tools::name).collect::<Vec<_>>().join(", "),
                        BUILTIN_ALIASES
                            .iter()
                            .copied()
                            .chain(self.aliases.keys().map(String::as_str))
                            .collect::<Vec<_>>()
                            .join(", ")
                    ),
                },
            };
            out = out.union(t);
        }
        Ok(out)
    }
}

/// The database to open and what may be done with it.
#[derive(Debug, PartialEq, Eq)]
pub struct Selected {
    pub db: PathBuf,
    pub policy: Policy,
}

/// The default configuration file: `mcp.yaml` next to `config.toml`.
pub fn default_config_path() -> PathBuf {
    cpasfait_core::paths::config_path().with_file_name("mcp.yaml")
}

/// Read the configuration (`config`, else the default file) and pick the
/// database: `db` is an entry's name or a database path. The file is
/// required (`cpasfait-mcp --init DB` writes one).
pub fn select(config: Option<&Path>, db: Option<&str>) -> Result<Selected> {
    let path = config.map(Path::to_owned).unwrap_or_else(default_config_path);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => bail!(
            "no configuration file {} (cpasfait-mcp --init DB-PATH writes one, everything read-only)",
            path.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    select_from(&text, db).with_context(|| format!("in {}", path.display()))
}

/// A configuration for the database at `db` where every tab is read-only.
pub fn init_text(db: &Path, tabs: &[TabInfo]) -> String {
    let mut out = String::from(
        "# cpasfait-mcp: what an AI agent may do, per database and per tab.\n\
         #\n\
         # A tab gets a list of tools and aliases: readonly (the list_* and get_*\n\
         # tools), fullaccess, none (the tab is hidden), or your own aliases.\n",
    );
    let mut line = String::from("# Tools:");
    for i in 0..tools::count() {
        let sep = if i + 1 == tools::count() { "." } else { "," };
        if line.len() + tools::name(i).len() + 2 > 78 {
            out.push_str(&line);
            out.push('\n');
            line = String::from("#");
        }
        line.push_str(&format!(" {}{sep}", tools::name(i)));
    }
    out.push_str(&line);
    out.push('\n');
    out.push_str(
        "# Tabs are named by name or id (an id survives renaming). Tabs not listed\n\
         # get `default`. `cpasfait-mcp --check` shows the result.\n\
         \n\
         # aliases:\n\
         #   journal: [readonly, add_note, start_work, stop_work]\n\
         \n\
         databases:\n",
    );
    out.push_str(&db_entry(db, tabs));
    out
}

/// The `databases:` entry of [`init_text`].
pub fn db_entry(db: &Path, tabs: &[TabInfo]) -> String {
    let name: String = db
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let name = if name.is_empty() { "main".to_owned() } else { name };
    let quote = |s: &str| serde_json::to_string(s).unwrap_or_default();
    let mut out = format!(
        "  {}:\n    path: {}\n    default: readonly\n    tabs:\n",
        quote(&name),
        quote(&db.to_string_lossy())
    );
    if tabs.is_empty() {
        out.push_str("      {}\n");
    }
    for t in tabs {
        // Two tabs of the same name: by id.
        let unique = tabs.iter().filter(|o| o.name == t.name).count() == 1;
        let key = if unique { t.name.clone() } else { t.id.to_string() };
        let note = if unique { format!("id {}", t.id) } else { t.name.replace('\n', " ") };
        out.push_str(&format!("      {}: readonly   # {note}\n", quote(&key)));
    }
    out
}

/// [`select`], from the configuration's text.
pub fn select_from(text: &str, db: Option<&str>) -> Result<Selected> {
    let file: File = serde_yaml_ng::from_str(text)?;
    for name in file.aliases.keys() {
        if BUILTIN_ALIASES.contains(&name.as_str()) || Tools::one(name).is_some() {
            bail!("alias {name:?} would hide the tool or alias of that name");
        }
    }
    if file.databases.is_empty() {
        bail!("no databases");
    }
    let entry_path = |e: &DbEntry| {
        e.path
            .as_deref()
            .map(expand)
            .unwrap_or_else(cpasfait_core::paths::default_db_path)
    };
    let names = || file.databases.keys().cloned().collect::<Vec<_>>().join(", ");
    let (name, entry) = match db {
        Some(db) => match file.databases.get_key_value(db) {
            Some(found) => found,
            None => {
                let want = same_file_key(&expand(db));
                file.databases
                    .iter()
                    .find(|(_, e)| same_file_key(&entry_path(e)) == want)
                    .with_context(|| format!("no database {db:?} (databases: {})", names()))?
            }
        },
        None => match file.databases.iter().collect::<Vec<_>>().as_slice() {
            [one] => *one,
            _ => {
                let want = same_file_key(&cpasfait_core::paths::default_db_path());
                file.databases
                    .iter()
                    .find(|(_, e)| same_file_key(&entry_path(e)) == want)
                    .with_context(|| format!("several databases, choose one with --db: {}", names()))?
            }
        },
    };
    let r = Resolver { aliases: &file.aliases };
    let context = |what: &str| format!("databases.{name}.{what}");
    let default = match &entry.default {
        Some(spec) => r.resolve(spec, &mut vec![]).with_context(|| context("default"))?,
        None => Tools::reads(),
    };
    let mut tabs = vec![];
    for (tab, spec) in &entry.tabs {
        let t = r
            .resolve(spec, &mut vec![])
            .with_context(|| context(&format!("tabs.{tab}")))?;
        tabs.push((tab.clone(), t));
    }
    Ok(Selected {
        db: entry_path(entry),
        policy: Policy { default, tabs },
    })
}

/// `~/` expanded.
fn expand(p: &str) -> PathBuf {
    match (p.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => Path::new(&home).join(rest),
        _ => PathBuf::from(p),
    }
}

/// To compare paths: canonical when the file exists.
fn same_file_key(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "
aliases:
  journal: [readonly, add_note, timer]
  timer: [start_work, stop_work]
databases:
  perso:
    path: /data/perso.db
    tabs:
      work: fullaccess
      diary: journal
      secret: none
      inbox: add_task
  shared:
    path: /data/shared.db
    default: [list_todo, get_task]
";

    fn names(t: Tools) -> String {
        t.describe()
    }

    #[test]
    fn databases_tabs_and_aliases() {
        let s = select_from(CONFIG, Some("perso")).unwrap();
        assert_eq!(s.db, PathBuf::from("/data/perso.db"));
        let p = &s.policy;
        assert_eq!(p.default, Tools::reads(), "readonly by default");
        let tab = |name: &str| TabInfo {
            id: cpasfait_core::TabId::new(),
            name: name.into(),
            remote: None,
            pending_move: None,
        };
        assert_eq!(names(p.for_tab(&tab("work"))), "full access");
        assert_eq!(names(p.for_tab(&tab("other"))), "read only");
        assert_eq!(names(p.for_tab(&tab("secret"))), "nothing");
        assert_eq!(names(p.for_tab(&tab("inbox"))), "add_task");
        assert_eq!(
            names(p.for_tab(&tab("diary"))),
            "list_tabs, list_todo, list_tasks, get_task, add_note, start_work, stop_work"
        );
        // By id too, before names.
        let mut by_id = p.clone();
        let t = tab("work");
        by_id.tabs.push((t.id.to_string(), Tools::NONE));
        assert!(by_id.for_tab(&t).is_empty());
        assert_eq!(p.offered(), Tools::all());

        let s = select_from(CONFIG, Some("/data/shared.db")).unwrap();
        assert_eq!(names(s.policy.default), "list_todo, get_task");
        assert_eq!(names(s.policy.offered()), "list_todo, get_task");

        let mut capped = select_from(CONFIG, Some("perso")).unwrap().policy;
        capped.cap(Tools::reads());
        assert_eq!(capped.offered(), Tools::reads());
    }

    #[test]
    fn init_makes_everything_read_only() {
        let tab = |name: &str| TabInfo {
            id: cpasfait_core::TabId::new(),
            name: name.into(),
            remote: None,
            pending_move: None,
        };
        let tabs = [tab("work"), tab("a: \"tricky\" # name"), tab("dup"), tab("dup")];
        let text = init_text(Path::new("/data/my db.sqlite"), &tabs);
        assert!(text.contains("  \"my_db\":\n    path: \"/data/my db.sqlite\"\n"), "{text}");
        assert!(text.contains(&format!("\"{}\": readonly   # dup", tabs[2].id)), "{text}");
        let s = select_from(&text, None).unwrap();
        assert_eq!(s.db, PathBuf::from("/data/my db.sqlite"));
        assert_eq!(s.policy.default, Tools::reads());
        assert_eq!(s.policy.tabs.len(), 4);
        for t in &tabs {
            assert_eq!(s.policy.for_tab(t), Tools::reads(), "{}", t.name);
        }
        assert!(s.policy.tabs.iter().any(|(k, _)| k == "a: \"tricky\" # name"));
        // No tabs yet.
        let s = select_from(&init_text(Path::new("/x.db"), &[]), None).unwrap();
        assert!(s.policy.tabs.is_empty());
    }

    #[test]
    fn mistakes() {
        let err = |text: &str, db: Option<&str>| format!("{:#}", select_from(text, db).unwrap_err());
        assert!(err(CONFIG, None).contains("several databases, choose one with --db: perso, shared"));
        assert!(err(CONFIG, Some("nope")).contains("no database \"nope\""));
        let e = err("databases: {a: {tabs: {work: [list_todo, rm]}}}", None);
        assert!(e.contains("databases.a.tabs.work") && e.contains("unknown tool or alias \"rm\""), "{e}");
        let e = err("aliases: {a: b, b: [a]}\ndatabases: {x: {default: a}}", None);
        assert!(e.contains("alias a refers to itself (a → b → a)"), "{e}");
        let e = err("aliases: {readonly: [add_task]}\ndatabases: {x: {}}", None);
        assert!(e.contains("would hide"), "{e}");
        assert!(err("databases: {x: {permissions: readonly}}", None).contains("unknown field"));
        assert!(err("databases: {}", None).contains("no databases"));
    }
}
