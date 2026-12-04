//! The whole of Light, minus the things that talk to the outside: the store, the index, and
//! the six commands that operate on them.
//!
//! Original work, copyright 2026 Krynex Labs, licensed FSL-1.1-ALv2.

use anyhow::{Context, Result, anyhow, bail};
use cyberbrain_core::blocks::{MAX_BLOCK_TOKENS, blocks_of};
use cyberbrain_core::links::link_targets;
use cyberbrain_core::store::Store;
use cyberbrain_core::types::{Frontmatter, Note, NoteId, NoteKind, RecallResult, Ring};
use cyberbrain_core::{Citation, frontmatter, provenance};
use cyberbrain_index::{Index, IndexStats, NoteFacts, RecallOptions, Visibility, content_hash};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// The directory a store lives in, inside a project.
pub const STORE_DIR: &str = ".cyberbrain";
/// Light's own configuration file. It sits beside the full product's `cyberbrain.toml` and
/// never touches it: a store that has been used with both should not have one tool's
/// defaults silently rewritten by the other.
pub const CONFIG_FILE: &str = "light.toml";
/// Held while Light changes the store (L8, 2026-10-31). Two `cbl write` of the same new name
/// both saw no note and both wrote the file; the second then failed on the index's name
/// check, after its file had replaced the first one's. Serialised, the second one finds the
/// note the first wrote and updates it. Between Light processes only: the full product does
/// not take this lock.
pub const LOCK_FILE: &str = ".light.lock";

/// Everything Light can be configured to do. If a knob is not here, it is not a knob: the
/// point of this product is that there is nothing to set up.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LightConfig {
    /// Token cap for rings 0 and 1 together, which ride along in every session.
    pub resident_cap_tokens: usize,
    /// Hits returned by `recall` unless told otherwise.
    pub n: usize,
    /// Candidates BM25 considers before the ranking is cut to `n`.
    pub k_lex: usize,
}

/// The most hits a recall returns, from `light.toml` or `-n`.
pub const N_MAX: usize = 100;
/// The most candidates BM25 weighs.
pub const K_LEX_MAX: usize = 10_000;

impl Default for LightConfig {
    fn default() -> Self {
        Self {
            resident_cap_tokens: 8192,
            n: 8,
            k_lex: 50,
        }
    }
}

impl LightConfig {
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(CONFIG_FILE);
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                let cfg: Self = toml::from_str(&text).with_context(|| {
                    format!("{} is not readable as configuration", path.display())
                })?;
                cfg.check()
                    .with_context(|| format!("in {}", path.display()))?;
                Ok(cfg)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// The ranges `n` and `k_lex` must lie in (L7, 2026-11-19). `k_lex = 100000000` made
    /// recall allocate 27 GB and abort, `k_lex = 0` found nothing without a word.
    fn check(&self) -> Result<()> {
        if !(1..=N_MAX).contains(&self.n) {
            bail!("n must be from 1 to {N_MAX}, not {}", self.n);
        }
        if !(1..=K_LEX_MAX).contains(&self.k_lex) {
            bail!("k_lex must be from 1 to {K_LEX_MAX}, not {}", self.k_lex);
        }
        Ok(())
    }

    pub fn write(&self, root: &Path) -> Result<PathBuf> {
        let path = root.join(CONFIG_FILE);
        let text = format!(
            "# Cyberbrain Light. Three settings, and you can delete the file to get the\n\
             # defaults back.\n\n\
             # Rings 0 and 1 are injected into every session; this caps what that costs.\n\
             resident_cap_tokens = {}\n\n\
             # Hits returned by `cbl recall`.\n\
             n = {}\n\n\
             # Candidates BM25 weighs before the list is cut to `n`.\n\
             k_lex = {}\n",
            self.resident_cap_tokens, self.n, self.k_lex
        );
        std::fs::write(&path, text).with_context(|| format!("writing {}", path.display()))?;
        Ok(path)
    }
}

/// Walk up from `from` looking for a store. A command works anywhere inside a project, which
/// is the difference between a tool you use and a tool you remember to cd for.
///
/// A store found that way is the session's rules, so it has to be this account's (2, 2026-11-10).
/// Before, the first `.cyberbrain/notes` above the working directory was taken, whoever it
/// belonged to: one left in /tmp or a shared parent put another account's ring 0 into the
/// session as the operator's invariants. Now, as git does with a repository it does not own:
///
/// - the first store met must be owned by the effective user and writable by nobody else
///   (no world write, and group write only for the user's own primary group, which is what
///   a umask of 002 with per-user groups gives); otherwise the walk stops with an error that
///   names it, and `--store` opens it on purpose;
/// - the walk does not go above the home directory when it started inside it;
/// - it does not cross into another file system.
///
/// It does not stop at a git root: a store at the root of a project often sits above a
/// nested repository (a frontend in its own repo, a submodule), and that is the case the walk
/// is for. On Windows ownership is not checked (it would need the security API, a dependency
/// this tool does not take); the README says so.
pub fn find_store(explicit: Option<PathBuf>, from: &Path) -> Result<PathBuf> {
    if let Some(p) = explicit {
        return Ok(p);
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    discover(from, Account::current(), home.as_deref())
}

/// Who is looking for a store: effective uid and gid. `None` where that is not checked.
#[derive(Clone, Copy, Debug)]
pub struct Account {
    pub uid: u32,
    pub gid: u32,
}

impl Account {
    #[cfg(unix)]
    pub fn current() -> Option<Self> {
        // SAFETY: geteuid and getegid cannot fail and touch no memory.
        Some(unsafe {
            Account {
                uid: libc::geteuid(),
                gid: libc::getegid(),
            }
        })
    }

    #[cfg(not(unix))]
    pub fn current() -> Option<Self> {
        None
    }
}

/// [`find_store`]'s walk, for a given account and home directory.
pub fn discover(from: &Path, me: Option<Account>, home: Option<&Path>) -> Result<PathBuf> {
    let home = home.filter(|h| from.starts_with(h));
    let start_dev = device(from);
    for dir in from.ancestors() {
        if start_dev.is_some() && device(dir) != start_dev {
            break;
        }
        let candidate = dir.join(STORE_DIR);
        if candidate.join("notes").is_dir() {
            if let Some(why) = refused(&candidate, me) {
                bail!(
                    "not using the store at {}: {why}. A store found by walking up has to be \
                     yours and writable only by you; open it on purpose with --store or \
                     CYBERBRAIN_STORE if you mean it, or run `cbl init` in your project",
                    candidate.display()
                );
            }
            return Ok(candidate);
        }
        if home.is_some_and(|h| dir == h) {
            break;
        }
    }
    bail!(
        "no store found in {} or any directory above it{}; run `cbl init` in your project",
        from.display(),
        if home.is_some() {
            " up to your home directory"
        } else {
            ""
        }
    )
}

#[cfg(unix)]
fn device(p: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(p).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn device(_: &Path) -> Option<u64> {
    None
}

/// Why `store` may not be taken by `me`, or `None` when it may.
#[cfg(unix)]
fn refused(store: &Path, me: Option<Account>) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let me = me?;
    let notes = store.join("notes");
    let dirs = [
        store.to_path_buf(),
        notes.clone(),
        notes.join("r0"),
        notes.join("r1"),
    ];
    // And the rule files in rings 0 and 1 (L14, 2026-11-19): a file others can write is a
    // rule they can rewrite, whatever its directory allows. Not followed through links, which
    // the store does not read anyway.
    let files = [notes.join("r0"), notes.join("r1")]
        .into_iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "md"));
    let dirs = dirs.into_iter().map(|d| (d, true));
    for (dir, is_dir) in dirs.chain(files.map(|f| (f, false))) {
        let meta = if is_dir {
            std::fs::metadata(&dir)
        } else {
            std::fs::symlink_metadata(&dir)
        };
        let Ok(meta) = meta else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let mode = meta.mode() & 0o7777;
        if meta.uid() != me.uid {
            return Some(format!(
                "{} belongs to uid {}, not to you (uid {})",
                dir.display(),
                meta.uid(),
                me.uid
            ));
        }
        if mode & 0o002 != 0 || (mode & 0o020 != 0 && meta.gid() != me.gid) {
            return Some(format!(
                "{} can be written by others (mode {mode:04o})",
                dir.display()
            ));
        }
    }
    None
}

#[cfg(not(unix))]
fn refused(_: &Path, _: Option<Account>) -> Option<String> {
    None
}

/// Open the index, and say in Light's words what to do when that fails (1, 2026-11-10).
///
/// The index library's own message for an index newer than the build ends in "delete the
/// index and rescan". For a store shared with the full Cyberbrain that is the wrong advice:
/// the index is the store's, the full product may keep in it what the notes do not give back,
/// and the right move is a newer `cbl`. So that error is replaced, not wrapped, and no other
/// error here suggests deleting anything either.
fn open_index(path: &Path) -> Result<Index> {
    match Index::open(path) {
        Ok(index) => Ok(index),
        Err(cyberbrain_core::Error::Index(msg))
            if msg.starts_with("database schema is version") =>
        {
            let found = msg.split_whitespace().nth(4).unwrap_or("?");
            bail!(
                "the index at {} has schema version {found}, newer than the version {} that \
                 cbl {} reads: a newer Cyberbrain wrote it. Upgrade cbl once a release reads \
                 it, which may not exist yet (`cargo install --locked cyberbrain-light`); \
                 meanwhile use that Cyberbrain on this store. The notes and the index \
                 are fine as they are and should stay where they are",
                path.display(),
                cyberbrain_index::SCHEMA_VERSION,
                env!("CARGO_PKG_VERSION"),
            )
        }
        Err(e) => Err(anyhow::Error::new(e).context(format!(
            "opening the index at {}; `cbl scan --full` rebuilds it from the notes, and sets \
             an index it cannot read aside first (renamed, not deleted)",
            path.display()
        ))),
    }
}

/// Whether an error says the index file is not a readable SQLite database: random bytes, a
/// truncated file, a damaged page. Not a lock, not a permission, not a newer schema: those
/// are not cured by building a new file, and the file stays where it is.
pub fn index_unreadable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        let s = c.to_string();
        s.contains("file is not a database")
            || s.contains("database disk image is malformed")
            || s.contains("database corruption")
    })
}

/// Rename an index Light cannot read, with its SQLite side files, to
/// `cyberbrain.db.broken` (then `.broken.1`, `.2` …), so a new one can be built in its place
/// (L4, 2026-11-19). Renamed and never deleted: the index belongs to the store, the full
/// Cyberbrain may keep things in it the notes do not give back, and whoever wants to look at
/// what broke still can. The side files go with it so the new database does not replay the
/// old one's journal.
pub fn set_index_aside(db: &Path) -> Result<PathBuf> {
    let base = {
        let mut s = db.as_os_str().to_owned();
        s.push(".broken");
        PathBuf::from(s)
    };
    let aside = (0u32..)
        .map(|n| {
            if n == 0 {
                base.clone()
            } else {
                let mut s = base.clone().into_os_string();
                s.push(format!(".{n}"));
                PathBuf::from(s)
            }
        })
        .find(|p| std::fs::symlink_metadata(p).is_err())
        .expect("a free name");
    std::fs::rename(db, &aside).with_context(|| {
        format!(
            "setting the unreadable index {} aside as {}",
            db.display(),
            aside.display()
        )
    })?;
    for side in ["-wal", "-shm", "-journal"] {
        let mut from = db.as_os_str().to_owned();
        from.push(side);
        let from = PathBuf::from(from);
        if std::fs::symlink_metadata(&from).is_ok() {
            let mut to = aside.as_os_str().to_owned();
            to.push(side);
            std::fs::rename(&from, PathBuf::from(&to))
                .with_context(|| format!("setting {} aside", from.display()))?;
        }
    }
    Ok(aside)
}

/// Exclusive until the returned file is dropped: Light's write lock on a store.
fn lock_store(root: &Path) -> Result<std::fs::File> {
    let path = root.join(LOCK_FILE);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.lock()
        .with_context(|| format!("locking {}", path.display()))?;
    Ok(file)
}

pub struct App {
    pub store: Store,
    pub index: Index,
    pub cfg: LightConfig,
    /// Whether an agent is asking rather than a person (L12, 2026-10-31). Since 0.2.4 also what
    /// keeps an agent from writing or forgetting rings 0 and 1 at the command line (L5,
    /// 2026-11-19), as the MCP tool always did. An agent's session
    /// start injected rings 0 and 1 whole, so `recall` leaves them out for it: a hit from them
    /// is a second copy of its own context. A person has no such context and gets them.
    /// `--ring 0|1` searches them either way. The full Cyberbrain decides it the same way.
    pub agent: bool,
    /// Whether a hook puts rings 0 and 1 into every session and subagent of this project
    /// (6, 2026-11-10). Only then does `agent` leave them out: without the hook the agent holds
    /// them nowhere, and recall is the only way it meets the operator's rules.
    pub resident_injected: bool,
    /// Where an unreadable index was moved by [`App::open_rebuilding`], and why it could not
    /// be read. The next full scan reports it.
    pub set_aside: Option<(PathBuf, String)>,
}

/// Whether the project a store sits in has hooks that inject rings 0 and 1 at the start of a
/// session and of a subagent: entries for both events in `.claude/settings.json` or
/// `settings.local.json`, written by `cbl install` or by the full Cyberbrain. Anything less —
/// no project around the store, an older install without SubagentStart, a hand-written entry
/// this cannot recognise — counts as not injected, and recall then searches the resident
/// rings too: a second copy is cheaper than an invariant the agent never saw.
pub fn resident_injected(store_root: &Path) -> bool {
    let Some(project) = store_root.parent() else {
        return false;
    };
    let mut session = false;
    let mut subagent = false;
    for file in ["settings.json", "settings.local.json"] {
        let Ok(text) = std::fs::read_to_string(project.join(".claude").join(file)) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        // Marked as ours or the full Cyberbrain's, and running the hook for this very event
        // (L15, 2026-11-19): the mark alone made a leftover entry without a command count,
        // and an agent's recall then left out rules no hook put anywhere.
        let ours = |event: &str, args: &[&str]| {
            v["hooks"][event].as_array().is_some_and(|list| {
                list.iter().any(|e| {
                    matches!(
                        e.get("_managedBy").and_then(serde_json::Value::as_str),
                        Some("cyberbrain-light" | "cyberbrain")
                    ) && args.iter().any(|a| runs_hook(e, a))
                })
            })
        };
        // The full Cyberbrain splits its session start in two since 0.7.10; the rings come
        // with `session-rings`.
        session |= ours("SessionStart", &["session-start", "session-rings"]);
        subagent |= ours("SubagentStart", &["subagent-start"]);
    }
    session && subagent
}

/// Whether a hook entry runs `… hook <arg>`: as `command` plus `args` (what `cbl install`
/// and the full Cyberbrain write) or as one command string.
fn runs_hook(entry: &serde_json::Value, arg: &str) -> bool {
    use serde_json::Value;
    entry["hooks"].as_array().is_some_and(|hooks| {
        hooks.iter().any(|h| {
            let Some(command) = h.get("command").and_then(Value::as_str) else {
                return false;
            };
            let args: Vec<&str> = h
                .get("args")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let words: Vec<&str> = command.split_whitespace().chain(args).collect();
            words.windows(2).any(|w| w == ["hook", arg])
        })
    })
}

/// Who is at this command line, the way the full Cyberbrain tells it: Claude Code sets
/// `CLAUDECODE` for the commands it runs, and `CYBERBRAIN_AGENT` lets any other harness say
/// the same. Attribution for the ordinary course of work, not a boundary: an agent controls
/// its own environment.
pub fn agent_from_env(var: impl Fn(&str) -> Option<String>) -> bool {
    AGENT_MARKERS
        .iter()
        .any(|k| var(k).is_some_and(|v| !v.trim().is_empty()))
}

/// The variables an agent harness sets for the commands it runs.
const AGENT_MARKERS: [&str; 2] = ["CLAUDECODE", "CYBERBRAIN_AGENT"];
/// The program name Claude Code runs under (`/proc/<pid>/comm`).
const CLAUDE_CODE_COMM: &str = "claude";

/// Whether this command runs for an agent: by its own environment, or (Linux) by the
/// environment and name of the processes above it (L5, 2026-11-19).
///
/// The environment alone is one `env -u CLAUDECODE` away from saying "operator". What a
/// command cannot change is its ancestors: `/proc/<pid>/environ` is the environment a process
/// started with, so the shell Claude Code opened for the command still shows `CLAUDECODE=1`,
/// and Claude Code itself is named `claude`. This is how the full Cyberbrain decides it, and
/// with the same limits: a process that left the tree (`setsid`, `nohup` whose parent exited,
/// cron, systemd-run) is no longer below the session, and macOS and Windows have only the
/// environment. A brake on the ordinary course of work, not a boundary.
pub fn agent_here() -> bool {
    if agent_from_env(|k| std::env::var(k).ok()) {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        let proc_ = |pid: u32, what: &str| std::fs::read(format!("/proc/{pid}/{what}")).ok();
        let me = std::process::id();
        if let Some(parent) = proc_(me, "stat").and_then(|s| parent_in_stat(&s)) {
            return agent_in_lineage(
                parent,
                |p| proc_(p, "stat").and_then(|s| parent_in_stat(&s)),
                |p| proc_(p, "comm").map(|c| String::from_utf8_lossy(&c).trim().to_string()),
                |p| proc_(p, "environ"),
            );
        }
    }
    false
}

/// The parent pid in a `/proc/<pid>/stat` line. The command name in parentheses may hold
/// spaces and parentheses itself, so the fields are counted from the last `)`.
#[cfg(target_os = "linux")]
fn parent_in_stat(stat: &[u8]) -> Option<u32> {
    let text = String::from_utf8_lossy(stat);
    let rest = &text[text.rfind(')')? + 1..];
    rest.split_whitespace().nth(1)?.parse().ok()
}

/// Walk from `start` up to PID 1: an ancestor named `claude`, or one whose environment holds
/// an agent marker, makes this an agent. Bounded, and a loop or an unreadable process ends
/// the walk.
pub fn agent_in_lineage(
    start: u32,
    parent: impl Fn(u32) -> Option<u32>,
    comm: impl Fn(u32) -> Option<String>,
    environ: impl Fn(u32) -> Option<Vec<u8>>,
) -> bool {
    let mut pid = start;
    let mut seen = HashSet::new();
    for _ in 0..128 {
        if pid <= 1 || !seen.insert(pid) {
            return false;
        }
        if comm(pid).as_deref() == Some(CLAUDE_CODE_COMM) {
            return true;
        }
        if let Some(env) = environ(pid) {
            let marked = env.split(|b| *b == 0).any(|kv| {
                AGENT_MARKERS.iter().any(|m| {
                    kv.strip_prefix(m.as_bytes())
                        .and_then(|v| v.strip_prefix(b"="))
                        .is_some_and(|v| !v.trim_ascii().is_empty())
                })
            });
            if marked {
                return true;
            }
        }
        match parent(pid) {
            Some(p) => pid = p,
            None => return false,
        }
    }
    false
}

/// What an agent is told when it reaches for rings 0 and 1 (L5, 2026-11-19).
fn operator_rings(what: &str, ring: Ring) -> anyhow::Error {
    anyhow!(
        "rings 0 and 1 belong to the operator, and this command runs in an agent session \
         (CLAUDECODE or CYBERBRAIN_AGENT is set here or in a process above it), so it does not \
         {what} ring {}. Propose the text to the operator instead; they run the command in a \
         terminal of their own, outside the agent session",
        ring.as_u8()
    )
}

impl App {
    /// Open an existing store.
    pub fn open(root: &Path) -> Result<Self> {
        let cfg = LightConfig::load(root)?;
        let store = Store::with_cap(root, cfg.resident_cap_tokens)
            .with_context(|| format!("opening the store at {}", root.display()))?;
        let index = open_index(&store.db_path())?;
        Ok(Self {
            store,
            index,
            cfg,
            agent: false,
            resident_injected: resident_injected(root),
            set_aside: None,
        })
    }

    /// Create the layout and the config, then open it. Running it twice is not an error and
    /// keeps whatever is already there.
    /// On a store with a `light.toml`, that file is kept and is what applies: `cap` is for a
    /// new store only, and the report says the cap the store has.
    pub fn init(root: &Path, cap: usize) -> Result<(Self, bool)> {
        let existed = root.join("notes").is_dir();
        let cfg = if root.join(CONFIG_FILE).exists() {
            LightConfig::load(root)?
        } else {
            LightConfig {
                resident_cap_tokens: cap,
                ..LightConfig::default()
            }
        };
        let had_models = root.join("models").exists();
        let store = Store::create(root, cfg.resident_cap_tokens)
            .with_context(|| format!("creating the store at {}", root.display()))?;
        // The core crate lays out the full product's store, models/ included. Light has no
        // model; an empty directory it made for one only raised the question (L20,
        // 2026-11-19). The full Cyberbrain creates it when it needs it.
        if !had_models {
            let _ = std::fs::remove_dir(store.models_dir());
        }
        if !root.join(CONFIG_FILE).exists() {
            cfg.write(root)?;
        }
        let index = open_index(&store.db_path())?;
        Ok((
            Self {
                store,
                index,
                cfg,
                agent: false,
                resident_injected: resident_injected(root),
                set_aside: None,
            },
            existed,
        ))
    }

    // ----- write ---------------------------------------------------------------------

    /// Exclusive until the returned file is dropped.
    fn lock(&self) -> Result<std::fs::File> {
        lock_store(self.store.root())
    }

    /// [`App::open`] for the two commands that rebuild the index, `scan --full` and
    /// `doctor --fix` (L4, 2026-11-19). An index that is not a readable database made both
    /// fail on the way in, and the error recommended exactly `scan --full`. Here such an index
    /// is set aside ([`set_index_aside`]) and a new one opened; the command then rebuilds it
    /// and says where the old file went. Any other failure is returned as it is.
    pub fn open_rebuilding(root: &Path) -> Result<Self> {
        match Self::open(root) {
            Ok(app) => Ok(app),
            Err(e) if index_unreadable(&e) => {
                let aside = {
                    let _lock = lock_store(root)?;
                    set_index_aside(&root.join("cyberbrain.db"))?
                };
                let mut app = Self::open(root)?;
                app.set_aside = Some((aside, format!("{:#}", e.root_cause())));
                Ok(app)
            }
            Err(e) => Err(e),
        }
    }

    pub fn write_note(&mut self, req: WriteRequest) -> Result<Written> {
        let _lock = self.lock()?;
        let name = req.name.trim().to_string();
        frontmatter::validate_name(&name).map_err(|why| anyhow!("name `{name}`: {why}"))?;
        if self.agent && req.ring.is_resident() {
            return Err(operator_rings("write", req.ring));
        }
        // The same checks for the command line and for MCP (L11, 2026-11-19).
        if req.body.trim().is_empty() {
            bail!("`{name}` has no text; an empty note is not a note");
        }
        if windows_device(&name) {
            bail!(
                "name `{name}` is a device name on Windows, where its file cannot be created; \
                 a store is meant to be cloned anywhere, so pick another"
            );
        }
        let target = self.store.note_path(req.ring, &name)?;
        if hidden_by_ignore(self.store.root(), &target) {
            bail!(
                "a .cyberbrainignore hides `{name}`: the note would be written and then left \
                 out of the index and the session start. Pick another name, or change the \
                 .cyberbrainignore first"
            );
        }

        let existing = match self.store.read(&name) {
            Ok(n) => Some(n),
            Err(cyberbrain_core::Error::NoSuchNote(_)) => None,
            Err(e) => return Err(e.into()),
        };
        if let Some(cur) = &existing
            && cur.front.ring != req.ring
        {
            // Moving a note between rings changes what it is allowed to override. That is a
            // decision, not a side effect of a `write`, so it is refused rather than done.
            bail!(
                "`{name}` already exists in ring {} and this write says ring {}; \
                 `cbl forget {name}` first if the move is what you mean",
                cur.front.ring.as_u8(),
                req.ring.as_u8()
            );
        }

        let now = jiff::Timestamp::now();
        let mut tags: Vec<String> = Vec::new();
        for t in req.tags {
            let t = t.trim().to_string();
            if !t.is_empty() && !tags.contains(&t) {
                tags.push(t);
            }
        }
        if let Some(cur) = &existing {
            tags = edited_tags(&cur.front.tags, tags);
        }
        let front = Frontmatter {
            id: existing
                .as_ref()
                .map(|n| n.front.id)
                .unwrap_or_else(NoteId::generate),
            name: name.clone(),
            ring: req.ring,
            kind: req.kind,
            created: existing.as_ref().map(|n| n.front.created).unwrap_or(now),
            updated: now,
            tags,
            links: link_targets(&req.body),
            // What Light does not edit, it keeps. Before 0.2.0 an edit with `cbl write` set
            // `retention` to nothing, and a store shared with the full Cyberbrain lost an
            // agreed deletion date, a supersession or a validity window that way.
            bereich: existing.as_ref().and_then(|n| n.front.bereich.clone()),
            retention: existing.as_ref().and_then(|n| n.front.retention.clone()),
            supersedes: existing
                .as_ref()
                .map(|n| n.front.supersedes.clone())
                .unwrap_or_default(),
            superseded_by: existing
                .as_ref()
                .and_then(|n| n.front.superseded_by.clone()),
            valid_from: existing.as_ref().and_then(|n| n.front.valid_from),
            invalid_at: existing.as_ref().and_then(|n| n.front.invalid_at),
            pii: Default::default(),
            // Recorded by the full Cyberbrain (0.10.6 on, `write --anchor`): the files the
            // note makes claims about and their hashes then. Light does not anchor, so it
            // keeps them as they are (L6, 2026-11-19).
            anchors: existing
                .as_ref()
                .map(|n| n.front.anchors.clone())
                .unwrap_or_default(),
            // Recorded by the full Cyberbrain (0.13.0 on, `write --evidence`): what the note
            // rests on and when that was last looked at. Light keeps both as they are.
            evidence: existing
                .as_ref()
                .map(|n| n.front.evidence.clone())
                .unwrap_or_default(),
            evidence_checked: existing.as_ref().and_then(|n| n.front.evidence_checked),
        };
        let note = Note {
            front,
            body: req.body,
            path: PathBuf::new(),
        };
        // Everything that can refuse this write is asked before the file is touched (L3,
        // 2026-11-19). The store's own checks (ring, cap, a name in another ring) come first;
        // then the index: a row under this name with another id belongs to a note whose file
        // is gone or now carries that other id, since this name resolves to no file or to the
        // one just read. Before, that row made `upsert_note` refuse after the new file was
        // already written, and the deleted text stayed findable while the new one was not.
        let bytes = self.store.validate_write(&note)?.1.len();
        if let Some(row) = self.index.note_by_name(&name)?
            && row.front.id != note.front.id
        {
            self.index.delete_note(&row.front.id)?;
        }
        let path = self.store.write(&note)?;
        let note = Note { path, ..note };

        let (blocks, oversized) = blocks_of(&note, MAX_BLOCK_TOKENS);
        let outcome = self.index.upsert_note(&note, &blocks, None)?;
        // Written all the same, since the person may mean it; but told that no session will
        // see it, only its name in the closing line.
        let warning = if note.front.ring.is_resident() {
            crate::hook::too_long_to_show(&note).map(|chars| {
                format!(
                    "this resident note takes ~{chars} characters at session start, and Claude \
                     Code shows at most 10,000 there: the hook will name it instead of showing \
                     it. Split it, or move what is not a rule to ring 2"
                )
            })
        } else {
            None
        };
        Ok(Written {
            warning,
            id: note.front.id,
            name,
            ring: note.front.ring,
            path: note.path,
            bytes,
            created: existing.is_none(),
            blocks: outcome.blocks,
            links: outcome.links,
            oversized: oversized.len(),
        })
    }

    // ----- scan ----------------------------------------------------------------------

    /// Rebuild the index from the notes tree. Incremental by default: a note whose content
    /// hash is unchanged is left alone. `--full` throws the index away first, which is safe
    /// because the index is derived from files you can read without this tool.
    pub fn scan(&mut self, full: bool) -> Result<ScanReport> {
        let _lock = self.lock()?;
        let started = std::time::Instant::now();
        if full && let Err(e) = self.index.clear() {
            // A file that opens and is damaged further in (L4, 2026-11-19).
            let e = anyhow::Error::new(e);
            if !index_unreadable(&e) {
                return Err(e);
            }
            let db = self.store.db_path();
            // Closed before it is moved: Windows does not rename an open file.
            drop(std::mem::replace(&mut self.index, Index::open_in_memory()?));
            let aside = set_index_aside(&db)?;
            self.index = open_index(&db)?;
            self.set_aside = Some((aside, format!("{:#}", e.root_cause())));
        }
        let listing = self.store.list()?;
        let mut report = ScanReport {
            skipped: listing
                .skipped
                .iter()
                .map(|s| format!("{}: {}", s.path.display(), s.reason))
                .collect(),
            set_aside: if full {
                self.set_aside.take().map(|(p, _)| p)
            } else {
                None
            },
            ..Default::default()
        };

        let mut seen: HashSet<NoteId> = HashSet::new();
        let mut unreadable: Vec<(PathBuf, String)> = Vec::new();
        // The id each readable listed file carries, by path.
        let mut read_ids: std::collections::HashMap<PathBuf, NoteId> = Default::default();
        let mut names: std::collections::HashMap<String, PathBuf> = Default::default();
        for entry in &listing.entries {
            let mut note = match self.store.read_path(&entry.path) {
                Ok(n) => n,
                Err(e) => {
                    // Said after the rows are settled, by what became of this file's row.
                    unreadable.push((self.on_disk(&entry.path), e.to_string()));
                    continue;
                }
            };
            read_ids.insert(self.on_disk(&entry.path), note.front.id);
            if !seen.insert(note.front.id) {
                report.skipped.push(format!(
                    "{}: id {} is already used by another note; ids are unique",
                    entry.path.display(),
                    note.front.id
                ));
                continue;
            }
            // A name is unique too (7, 2026-11-10). Two files of one name in two rings made
            // the index refuse the second, and the `?` below stopped the whole scan — after
            // `--full` had emptied the index. The first in listing order (the lower ring)
            // keeps the name; the other is skipped and named, like an unreadable note.
            if let Some(first) = names.get(&note.front.name) {
                seen.remove(&note.front.id);
                report.skipped.push(format!(
                    "{}: the name `{}` is already used by {}; names are unique, rename or \
                     remove one of them",
                    entry.path.display(),
                    note.front.name,
                    first.display()
                ));
                continue;
            }
            names.insert(note.front.name.clone(), entry.path.clone());

            // Links are derived from the body, never hand-maintained, so scan writes them back.
            let targets = link_targets(&note.body);
            if targets != note.front.links {
                note.front.links = targets;
                if self.store.write(&note).is_ok() {
                    report.links_written_back += 1;
                }
            }

            let hash = content_hash(&note);
            if !full
                && let Some((known, _)) = self.index.fingerprint(&note.front.id)?
                && known == hash
            {
                report.unchanged += 1;
                continue;
            }
            let (blocks, oversized) = blocks_of(&note, MAX_BLOCK_TOKENS);
            report.oversized += oversized.len();
            // The index can still hold the name under another id. When that row's note is
            // gone — its file deleted, or the file now carries this note's id (L3,
            // 2026-11-19) — the row goes and this note takes its place. When the other
            // note is still on disk under its id, it is a real clash: skipped and named,
            // and the scan goes on.
            let mut outcome = self.index.upsert_note(&note, &blocks, None);
            if let Err(cyberbrain_core::Error::Index(msg)) = &outcome
                && msg.contains("is already used by")
                && let Some(row) = self.index.note_by_name(&note.front.name)?
                && self.row_is_stale(&row, &entry.path)
            {
                self.index.delete_note(&row.front.id)?;
                report.removed += 1;
                outcome = self.index.upsert_note(&note, &blocks, None);
            }
            let outcome = match outcome {
                Ok(o) => o,
                Err(cyberbrain_core::Error::Index(msg)) if msg.contains("is already used by") => {
                    report.skipped.push(format!(
                        "{}: {msg}; names are unique, rename or remove one of them",
                        entry.path.display()
                    ));
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            if outcome.replaced {
                report.updated += 1;
            } else {
                report.added += 1;
            }
            report.blocks += outcome.blocks;
        }

        // Notes that left the tree leave the index with them. Only those (L3, 2026-10-31): a
        // note that is listed but could not be read is still there, and dropping its rows
        // turned "skipped" into "deleted" — the full product looks at the file before a row
        // goes, and so does this. A note `.cyberbrainignore` hides leaves the index, which is
        // what the file is for, and is counted as ignored rather than as gone.
        let listed: HashSet<PathBuf> = listing
            .entries
            .iter()
            .map(|e| self.on_disk(&e.path))
            .collect();
        for record in self.index.notes()? {
            if seen.contains(&record.front.id) {
                continue;
            }
            let path = self.home_of(&record);
            // Listed and unreadable: kept until it can be read (L3, 2026-10-31). Listed and
            // read, but with another id: this row's note is gone, whatever took its file
            // (L3, 2026-11-19).
            if listed.contains(&path) && read_ids.get(&path).is_none_or(|id| *id == record.front.id)
            {
                continue;
            }
            self.index.delete_note(&record.front.id)?;
            if listed.contains(&path) {
                report.removed += 1;
            } else if path.is_file() {
                report.ignored += 1;
            } else {
                report.removed += 1;
            }
        }

        // What the scan says about a file it could not read follows what became of its row
        // (L8, 2026-11-19): a note moved to another ring by hand cannot be read there, and
        // its row left with the old path. "Kept in the index" was said all the same.
        let kept: HashSet<PathBuf> = self
            .index
            .notes()?
            .iter()
            .map(|r| self.home_of(r))
            .collect();
        for (path, e) in unreadable {
            report.skipped.push(format!(
                "{} ({}; fix the file and scan again)",
                shorter(&e, &path),
                if kept.contains(&path) {
                    "kept in the index as it was"
                } else {
                    "not in the index"
                }
            ));
        }

        report.stats = Some(self.index.stats()?);
        report.ms = started.elapsed().as_millis() as u64;
        Ok(report)
    }

    // ----- recall --------------------------------------------------------------------

    pub fn recall(&self, query: &str, n: usize, ring: Option<Ring>) -> Result<RecallResult> {
        let skip_resident = self.agent && self.resident_injected && ring.is_none();
        let opts = RecallOptions {
            n,
            k_lex: self.cfg.k_lex,
            // No embedder exists in this product, so no candidates are asked for.
            k_sem: 0,
            ring,
            ..RecallOptions::default()
        };
        // Rings 0 and 1 are left out before the candidates are cut to `k_lex`, not after
        // (5, 2026-11-10). `skip_resident` drops them from the ranked list, so fifty resident
        // blocks with the word took every candidate and a ring 2 note that had it too came
        // back as no hits. A visibility filter is applied inside the lexical query.
        let mut result = again_if_vanished(|| {
            if skip_resident {
                self.index.recall_visible(query, None, &opts, &NotResident)
            } else {
                self.index.recall(query, None, &opts)
            }
        })?;
        if self.agent && !self.resident_injected && ring.is_none() {
            result.caveats.push(
                "rings 0 and 1 were searched as well: no hook in this project puts them into \
                 the session (`cbl install` adds one)"
                    .into(),
            );
        }
        if skip_resident {
            result.caveats.push(
                "rings 0 and 1 were not searched: they are in the session context already; \
                 ask with --ring 0 or --ring 1 (MCP: `ring`) to search them"
                    .into(),
            );
        }
        // An index that holds nothing beside notes on disk was deleted or replaced (L10,
        // 2026-11-19); "no hits" alone read as "nothing about it here".
        if self.index.stats()?.notes == 0 {
            let on_disk = self.store.list()?.entries.len();
            if on_disk > 0 {
                result.caveats.push(format!(
                    "the index is empty but {on_disk} note(s) are on disk: run `cbl scan` to \
                     index them"
                ));
            }
        }
        // The index says "no embedder configured", which is true of the store and wrong
        // about the tool: nothing here is misconfigured. Say what is actually the case.
        result.caveats.retain(|c| !c.starts_with("semantic search"));
        result.caveats.push(
            "search is lexical: it matches the words in the text, not the meaning. \
             Cyberbrain adds semantic search; Light does not have it."
                .into(),
        );
        Ok(result)
    }

    /// Expand a citation to the block it points at, plus the note it came from.
    pub fn expand(&self, citation: &str) -> Result<Expanded> {
        let cit: Citation = citation.parse().map_err(|_| {
            anyhow!("`{citation}` is not a citation; they look like r2-a91f2c33e1bd")
        })?;
        let (block, record) = self
            .index
            .resolve(&cit)?
            .ok_or_else(|| anyhow!("no block carries the citation `{citation}`"))?;
        let note = self.store.read(&record.front.name)?;
        // What recall marks on a hit, the expansion marks on the note (3, 2026-11-10): the
        // model reads this text, and an imported e-mail must not read like any other note.
        // A note is replaced when it names its successor or another note names it in
        // `supersedes`.
        let now = jiff::Timestamp::now();
        // One query over the notes that name a successor, the one recall asks (L27,
        // 2026-11-19): before, every index row was loaded for this, and a successor whose
        // `valid_from` lay ahead counted already, where recall did not count it.
        let superseded_by = match note.front.superseded_by.clone() {
            Some(s) => Some(s),
            None => self.index.superseded()?.remove(&note.front.name),
        };
        Ok(Expanded {
            citation: cit.to_string(),
            name: record.front.name.clone(),
            ring: record.front.ring,
            untrusted: provenance::untrusted_source(&note.front.tags),
            superseded_by,
            valid_from: note.front.valid_from.filter(|t| *t > now),
            invalid_at: note.front.invalid_at.filter(|t| *t <= now),
            block: block.text,
            body: note.body,
        })
    }

    // ----- forget --------------------------------------------------------------------

    /// Delete a note and everything derived from it. Light keeps no erasure record: that is
    /// a compliance artefact and this product does not claim to produce them.
    pub fn forget(&mut self, name: &str) -> Result<Forgotten> {
        let _lock = self.lock()?;
        let note = self.store.read(name)?;
        if self.agent && note.front.ring.is_resident() {
            return Err(operator_rings("forget a note in", note.front.ring));
        }
        let erasure = self.index.delete_note(&note.front.id)?;
        let path = self.store.remove(name)?;
        Ok(Forgotten {
            name: name.to_string(),
            ring: note.front.ring,
            path,
            blocks: erasure.counts.blocks,
            links: erasure.counts.links_out,
        })
    }

    // ----- status and doctor ---------------------------------------------------------

    pub fn status(&self) -> Result<Status> {
        let listing = self.store.list()?;
        let mut by_ring = [0usize; 5];
        for e in &listing.entries {
            by_ring[e.ring.as_u8() as usize] += 1;
        }
        Ok(Status {
            root: self.store.root().to_path_buf(),
            notes: listing.entries.len(),
            by_ring,
            skipped: listing.skipped.len(),
            resident_tokens: self.store.resident_tokens()?,
            resident_cap: self.store.resident_cap(),
            stats: self.index.stats()?,
            db_bytes: std::fs::metadata(self.store.db_path())
                .map(|m| m.len())
                .unwrap_or(0),
        })
    }

    /// The footprint, the integrity checks, and — with `--fix` — the two repairs that are
    /// safe to make without asking: reindex what drifted, and compact the database.
    pub fn doctor(&mut self, fix: bool) -> Result<Doctor> {
        // Opened by `open_rebuilding` over an unreadable index: rebuilt first, then checked.
        if fix && let Some((aside, why)) = self.set_aside.clone() {
            let mut report = self.scan(true)?;
            // Said once, in the finding below.
            report.set_aside = None;
            let mut d = self.doctor(true)?;
            d.findings.insert(
                0,
                format!(
                    "the index could not be read ({why}); it was set aside as {} and rebuilt \
                     from the notes",
                    aside.display()
                ),
            );
            d.repaired.get_or_insert(report);
            return Ok(d);
        }
        let mut findings = self.index.integrity()?;
        let listing = self.store.list()?;

        let mut on_disk: HashSet<NoteId> = HashSet::new();
        let mut drifted = 0usize;
        let mut unreadable: HashSet<PathBuf> = HashSet::new();
        for entry in &listing.entries {
            match self.store.read_path(&entry.path) {
                Ok(note) => {
                    on_disk.insert(note.front.id);
                    match self.index.fingerprint(&note.front.id)? {
                        Some((hash, _)) if hash == content_hash(&note) => {}
                        _ => drifted += 1,
                    }
                }
                Err(_) => {
                    unreadable.insert(self.on_disk(&entry.path));
                }
            }
        }
        // A row whose note is listed but unreadable is not an orphan: the file is there, and
        // `scan` keeps the row until it can be read again (L3).
        let orphaned = self
            .index
            .notes()?
            .into_iter()
            .filter(|r| !on_disk.contains(&r.front.id) && !unreadable.contains(&self.home_of(r)))
            .count();
        if !unreadable.is_empty() {
            findings.push(format!(
                "{} note(s) cannot be read; they keep their place in the index until fixed \
                 (`cbl scan` names them)",
                unreadable.len()
            ));
        }
        if drifted > 0 {
            findings.push(format!("{drifted} note(s) on disk differ from the index"));
        }
        if orphaned > 0 {
            findings.push(format!(
                "{orphaned} note(s) in the index no longer exist on disk"
            ));
        }

        let mut repaired = None;
        if fix && (drifted > 0 || orphaned > 0) {
            repaired = Some(self.scan(false)?);
        }
        let before = self.db_bytes();
        if fix {
            self.index.vacuum()?;
        }
        Ok(Doctor {
            notes: listing.entries.len(),
            notes_bytes: listing
                .entries
                .iter()
                .filter_map(|e| std::fs::metadata(&e.path).ok().map(|m| m.len()))
                .sum(),
            db_bytes_before: before,
            db_bytes_after: self.db_bytes(),
            findings,
            repaired,
        })
    }

    /// Whether an index row that holds a name another note now claims belongs to a note
    /// that is gone: its file is missing, is the file `claimant` was read from, or carries
    /// another id. An unreadable file keeps its row, as everywhere in scan.
    fn row_is_stale(&self, row: &cyberbrain_index::NoteRecord, claimant: &Path) -> bool {
        let path = self.home_of(row);
        if path == self.on_disk(claimant) || !path.is_file() {
            return true;
        }
        self.store
            .read_path(&path)
            .is_ok_and(|n| n.front.id != row.front.id)
    }

    /// Where the note of an index row lives in this store: its ring directory and name, the
    /// only place `read_path` accepts it (L8, 2026-11-19). The path column is what the writer
    /// saw, absolute, and in a copied or moved store it names the original's file: a note
    /// deleted in the copy counted as hidden by `.cyberbrainignore` while the original kept it.
    fn home_of(&self, row: &cyberbrain_index::NoteRecord) -> PathBuf {
        self.store
            .note_path(row.front.ring, &row.front.name)
            .unwrap_or_else(|_| self.on_disk(&row.path))
    }

    /// A path from the listing or from the index, as the file it names. The index may hold
    /// it relative to the store root.
    fn on_disk(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.store.root().join(path)
        }
    }

    fn db_bytes(&self) -> u64 {
        std::fs::metadata(self.store.db_path())
            .map(|m| m.len())
            .unwrap_or(0)
    }
}

/// Names Windows reserves for devices, with or without an extension: a file of that name
/// cannot be created there, and a store is a directory in a repository anyone may clone.
fn windows_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

/// Whether a `.cyberbrainignore` keeps `path` (a note file inside a ring directory) out of
/// the store's listing: the one at the store root, the one in `notes/` and the one in the
/// ring directory, the nearer one deciding, as the listing reads them.
pub(crate) fn hidden_by_ignore(root: &Path, path: &Path) -> bool {
    use ignore::gitignore::GitignoreBuilder;
    let notes = root.join("notes");
    let ring_dir = path.parent().unwrap_or(&notes).to_path_buf();
    let files = [
        (
            ring_dir.clone(),
            ring_dir.join(cyberbrain_core::store::IGNORE_FILE),
        ),
        (
            notes.clone(),
            notes.join(cyberbrain_core::store::IGNORE_FILE),
        ),
        (
            root.to_path_buf(),
            root.join(cyberbrain_core::store::IGNORE_FILE),
        ),
    ];
    for (base, file) in files {
        if !file.is_file() {
            continue;
        }
        let mut b = GitignoreBuilder::new(&base);
        if b.add(&file).is_some() {
            continue;
        }
        let Ok(matcher) = b.build() else { continue };
        let m = matcher.matched_path_or_any_parents(path, false);
        if m.is_ignore() {
            return true;
        }
        if m.is_whitelist() {
            return false;
        }
    }
    false
}

/// Run a recall again when a hit vanished between the ranking and the read of its block (L9,
/// 2026-11-19): a `scan --full` in another process empties the index and fills it again,
/// and a recall that ran into the middle failed. A few tries, a short wait between them; any
/// other error is returned at once.
pub fn again_if_vanished<T>(
    mut f: impl FnMut() -> cyberbrain_core::Result<T>,
) -> cyberbrain_core::Result<T> {
    let mut tries = 0;
    loop {
        match f() {
            Err(cyberbrain_core::Error::Index(msg))
                if msg.contains("vanished during recall") && tries < 3 =>
            {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(20 * tries));
            }
            other => return other,
        }
    }
}

/// An error about `path` as one line that names the path once: the store's errors name it
/// already, and `scan` printed it twice.
fn shorter(e: &str, path: &Path) -> String {
    let shown = path.display().to_string();
    if e.contains(&shown) {
        e.to_string()
    } else {
        format!("{shown}: {e}")
    }
}

/// Every note but rings 0 and 1, for a recall on behalf of a reader who holds them already.
struct NotResident;

impl Visibility for NotResident {
    fn admits(&self, note: &NoteFacts<'_>) -> bool {
        !note.ring.is_resident()
    }
}

/// The tags an edit leaves on a note (L2, 2026-10-31). No tags given keeps the ones it has:
/// the MCP `write` has no tags at all, and an edit with `cbl write` that does not mention
/// them is not a request to remove them. Tags given replace the others, except provenance:
/// `trust:untrusted` and every `src:` tag stay, and `trust:trusted` does not undo an untrusted
/// mark. Recall and the expansion of a citation mark a note as from outside by these tags, in
/// the JSON and, since 0.2.2, in the text a person or the model reads (`render`), and whoever
/// writes here — a person or the model, which reaches `cbl write` through its shell too — must
/// not be able to wash that out with an overwrite. Taking it off is an edit of the file, by
/// hand.
fn edited_tags(old: &[String], given: Vec<String>) -> Vec<String> {
    if given.is_empty() {
        return old.to_vec();
    }
    let was_untrusted = provenance::is_untrusted(old);
    let mut tags: Vec<String> = given
        .into_iter()
        .filter(|t| !(was_untrusted && t == "trust:trusted"))
        .collect();
    for t in old {
        let provenance = t == provenance::UNTRUSTED || t.starts_with("src:");
        if provenance && !tags.contains(t) {
            tags.push(t.clone());
        }
    }
    tags
}

// ----- request and report types ------------------------------------------------------

pub struct WriteRequest {
    pub ring: Ring,
    pub kind: NoteKind,
    pub name: String,
    pub body: String,
    pub tags: Vec<String>,
}

#[derive(Serialize, Debug)]
pub struct Written {
    pub id: NoteId,
    pub name: String,
    pub ring: Ring,
    #[serde(serialize_with = "cyberbrain_core::path_serde::slash")]
    pub path: PathBuf,
    pub bytes: usize,
    pub created: bool,
    pub blocks: usize,
    pub links: usize,
    pub oversized: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

#[derive(Serialize, Default)]
pub struct ScanReport {
    pub added: usize,
    pub updated: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub ignored: usize,
    pub blocks: usize,
    pub oversized: usize,
    pub links_written_back: usize,
    pub skipped: Vec<String>,
    /// Where an index that could not be read was moved before this scan rebuilt it.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "cyberbrain_core::path_serde::slash_opt"
    )]
    pub set_aside: Option<PathBuf>,
    pub ms: u64,
    pub stats: Option<IndexStats>,
}

#[derive(Serialize)]
pub struct Expanded {
    pub citation: String,
    pub name: String,
    pub ring: Ring,
    /// Where the note came from, when it is tagged `trust:untrusted`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub untrusted: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// Set only when it lies in the future: the note does not hold yet.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<jiff::Timestamp>,
    /// Set only when it lies in the past: the note held until then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invalid_at: Option<jiff::Timestamp>,
    pub block: String,
    pub body: String,
}

#[derive(Serialize, Debug)]
pub struct Forgotten {
    pub name: String,
    pub ring: Ring,
    #[serde(serialize_with = "cyberbrain_core::path_serde::slash")]
    pub path: PathBuf,
    pub blocks: usize,
    pub links: usize,
}

#[derive(Serialize)]
pub struct Status {
    #[serde(serialize_with = "cyberbrain_core::path_serde::slash")]
    pub root: PathBuf,
    pub notes: usize,
    pub by_ring: [usize; 5],
    pub skipped: usize,
    pub resident_tokens: usize,
    pub resident_cap: usize,
    pub stats: IndexStats,
    pub db_bytes: u64,
}

#[derive(Serialize)]
pub struct Doctor {
    pub notes: usize,
    pub notes_bytes: u64,
    pub db_bytes_before: u64,
    pub db_bytes_after: u64,
    pub findings: Vec<String>,
    pub repaired: Option<ScanReport>,
}
