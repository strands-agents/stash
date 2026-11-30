//! `stash configure`: the questions that create or edit a config file,
//! asked one after another.
//!
//! The wizard edits the file itself, as a `toml_edit` document, so the
//! comments, the order, and the layout of what an answer leaves alone stay as
//! they were. The questions of the top-level keys are written here. The
//! questions of a source come from its kind's schema (`stash_config::schema`);
//! the wizard asks them on one source's keys, then writes the keys that changed
//! back into the document. A new file walks every part. Then a menu lets the
//! user walk one part again, or save. An answer is checked by itself; Save
//! checks the whole file with the parser that `create` uses.

use std::io::{self, IsTerminal};
use std::path::Path;

use cliclack::{confirm, input, log, multiselect, select};
use serde_json::{Map, Value};
use stash_config::defaults;
use stash_config::schema::{Field, Shape, fields};
use stash_config::{AnySourceConfig, COMMON_KEYS, ConfigError, MAX_SOURCES, load_config_str};
use stash_daemon::configuration::validate_name;
use stash_daemon::home::StashHome;
use stash_sync::Harness;
use toml_edit::{Array, DocumentMut, InlineTable, Item, Table, TableLike};

use crate::output::{DIM, LITERAL};
use crate::{ConfigureArgs, CreateArgs};

/// An answer's outcome: `Err` is why the answer is refused.
type Checked = Result<(), String>;

pub fn run(args: ConfigureArgs, home: &StashHome) -> i32 {
    match run_inner(args, home) {
        Ok(Some(create)) => super::create::run(create, home, None),
        Ok(None) => 0,
        Err(error) => {
            ::tracing::error!("configure: {error}");
            1
        }
    }
}

/// Write the config, and return the `create` that the user asked for, if any.
fn run_inner(args: ConfigureArgs, home: &StashHome) -> Result<Option<CreateArgs>, String> {
    // The prompts read keys in raw mode, so both ends must be a real terminal.
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("configure is interactive and requires a terminal".into());
    }

    let existing = load_existing(&args.config)?;
    let editing_existing = existing.is_some();
    let mut doc = existing.unwrap_or_else(new_config);

    let path = args.config.display();
    let io = |error: io::Error| error.to_string();
    cliclack::intro(format!("stash configure  {path}")).map_err(io)?;
    let finish = |doc: &DocumentMut| save(doc, &args.config, home);

    match walk(&mut doc, editing_existing, finish) {
        Ok(()) => {}
        // Esc or Ctrl-C at any question.
        Err(error) if error.kind() == io::ErrorKind::Interrupted => {
            cliclack::outro_cancel("configure cancelled; nothing was written").map_err(io)?;
            return Ok(None);
        }
        Err(error) => return Err(io(error)),
    }

    // The file is written, so a cancel from here on only skips the create.
    let create = match create_now(&doc, &args.config) {
        Err(error) if error.kind() == io::ErrorKind::Interrupted => None,
        other => other.map_err(io)?,
    };
    match &create {
        Some(create) => cliclack::outro(format!("Wrote {path}. Creating mount {}.", create.name)),
        None => cliclack::outro(format!(
            "Wrote {path}. Run `{LITERAL}stash create <name> --config {path}{LITERAL:#}` to create a mount from it."
        )),
    }
    .map_err(io)?;
    Ok(create)
}

/// Ask whether to create a mount from the file at `path` now: its name, and
/// whether to attach this directory when the config names a harness.
fn create_now(doc: &DocumentMut, path: &Path) -> io::Result<Option<CreateArgs>> {
    if !confirm("Create the mount now?")
        .initial_value(true)
        .interact()?
    {
        return Ok(None);
    }
    let name: String = input(header(
        "Mount name",
        "The name that `attach`, `search`, and `delete` use for this mount.",
    ))
    .validate(|name: &String| validate_name(name.trim()).map_err(|error| error.to_string()))
    .interact()?;
    let attach = !harness_types(doc).is_empty()
        && confirm(header(
            "Attach this directory?",
            "Installs the harness hooks and steering here, as `stash attach` does.",
        ))
        .initial_value(true)
        .interact()?;
    Ok(Some(CreateArgs {
        name: name.trim().to_string(),
        session_id: None,
        config: path.to_path_buf(),
        attach: attach.then(|| Some(".".into())),
        global: false,
        no_mcp: false,
    }))
}

/// Check the finished config as `create` does, and write it.
fn save(doc: &DocumentMut, path: &Path, home: &StashHome) -> Result<(), String> {
    let text = doc.to_string();
    stash_daemon::configuration::check_create(home, &text)
        .map_err(|error| format!("not valid: {error}"))?;
    stash_persistence::write_atomic(path, text.as_bytes()).map_err(|error| error.to_string())
}

/// The config at `path`, or `None` if there is no file yet. A file that does
/// not read into the config's types is not opened, because a question could
/// not show a value of the wrong type. A file with a template variable is not
/// read into its types, as at `create`.
fn load_existing(path: &Path) -> Result<Option<DocumentMut>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("could not read {}: {error}", path.display())),
    };
    let unreadable = |error: String| format!("{} cannot be edited: {error}", path.display());
    let variables =
        stash_config::template::variables(&text).map_err(|error| unreadable(error.to_string()))?;
    if variables.is_empty() {
        stash_config::read_document(&text).map_err(|error| unreadable(error.to_string()))?;
    }
    text.parse::<DocumentMut>()
        .map(Some)
        .map_err(|error| unreadable(error.to_string()))
}

/// Where a new config starts: a mount point under this directory and the
/// Claude harness, each a single Enter from accepted.
fn new_config() -> DocumentMut {
    let mut doc = DocumentMut::new();
    doc.insert("version", toml_edit::value(stash_config::CONFIG_VERSION));
    if let Ok(path) = std::path::absolute("context") {
        doc.insert(
            "mount_point",
            toml_edit::value(path.to_string_lossy().into_owned()),
        );
    }
    set_harnesses(&mut doc, &["claude".to_string()]);
    doc
}

#[derive(Clone, PartialEq, Eq)]
enum MenuOptions {
    Save,
    MountPoint,
    /// A source, by its kind and its name.
    Source(String, String),
    AddSource,
    Harness,
    Advanced,
}

fn walk(
    doc: &mut DocumentMut,
    existing: bool,
    save: impl Fn(&DocumentMut) -> Result<(), String>,
) -> io::Result<()> {
    if !existing {
        mount_point(doc)?;
        while sources(doc).len() < MAX_SOURCES {
            let offer = if sources(doc).is_empty() {
                "Add a source?"
            } else {
                "Add another source?"
            };
            let help = "Each mount also has a local store of notes, with or without a source.";
            if !confirm(header(offer, help))
                .initial_value(sources(doc).is_empty())
                .interact()?
            {
                break;
            }
            source(doc, None)?;
        }
        harness(doc)?;
        extraction(doc)?;
        if confirm(header(
            "Customize advanced settings?",
            "Caching. No keeps the defaults.",
        ))
        .initial_value(false)
        .interact()?
        {
            advanced(doc)?;
        }
    }
    loop {
        match menu(doc)? {
            MenuOptions::Save => match save(doc) {
                Ok(()) => return Ok(()),
                Err(message) => log::error(message)?,
            },
            MenuOptions::MountPoint => mount_point(doc)?,
            MenuOptions::Source(kind, name) => source(doc, Some((kind, name)))?,
            MenuOptions::AddSource => source(doc, None)?,
            MenuOptions::Harness => {
                harness(doc)?;
                extraction(doc)?;
            }
            MenuOptions::Advanced => advanced(doc)?,
        }
    }
}

fn menu(doc: &DocumentMut) -> io::Result<MenuOptions> {
    let mut menu = select("What next?")
        .item(MenuOptions::Save, "Save", "")
        .item(
            MenuOptions::MountPoint,
            "Edit mount point",
            text_at(doc, &["mount_point"]).unwrap_or_default(),
        );
    let sources = sources(doc);
    for (kind, name) in &sources {
        menu = menu.item(
            MenuOptions::Source(kind.clone(), name.clone()),
            format!("Edit source {name}"),
            kind,
        );
    }
    if sources.len() < MAX_SOURCES {
        menu = menu.item(MenuOptions::AddSource, "Add a source", "");
    }
    let harnesses = harness_types(doc);
    let harnesses = if harnesses.is_empty() {
        "none".to_string()
    } else {
        harnesses.join(", ")
    };
    menu.item(MenuOptions::Harness, "Edit harnesses", harnesses)
        .item(MenuOptions::Advanced, "Edit advanced settings", "caching")
        .interact()
}

fn mount_point(doc: &mut DocumentMut) -> io::Result<()> {
    let current = text_at(doc, &["mount_point"]);
    ask_text(
        doc,
        "Mount point",
        "Where the read-only tree appears. Give an absolute path, with no ~ in it.",
        current,
        "",
        |doc, path| {
            let path = path.ok_or("mount_point is required")?;
            set_at(doc, &["mount_point"], Some(path.into()));
            problem_at(doc, "mount_point")
        },
    )
}

fn harness(doc: &mut DocumentMut) -> io::Result<()> {
    let mut prompt = multiselect(header(
        "Harnesses",
        "The agent harnesses that `attach` installs hooks into. Space selects; none means no harness.",
    ))
    .required(false)
    .initial_values(harness_types(doc));
    for harness in Harness::ALL {
        let hint = match harness {
            Harness::Claude => {
                "Claude Code: hooks in .claude/settings.local.json, steering in CLAUDE.md"
            }
            Harness::Kiro => "Kiro: hooks in .kiro/hooks, steering in .kiro/steering",
            Harness::Codex => "Codex: hooks in .codex/hooks.json, steering in AGENTS.md",
        };
        prompt = prompt.item(harness.as_str().to_string(), harness.as_str(), hint);
    }
    answer(
        doc,
        || prompt.interact(),
        |doc, kinds| {
            set_harnesses(doc, &kinds);
            Ok(())
        },
    )
    .map(drop)
}

/// One question for the mount: whether the hooks of its harnesses ask the agent
/// for notes. A config with no harness has no hook to ask.
fn extraction(doc: &mut DocumentMut) -> io::Result<()> {
    if harness_types(doc).is_empty() {
        return Ok(());
    }
    let on = confirm(header(
        "Ask the agent for notes?",
        "At a turn end, a hook asks the agent to keep a note when enough new context has built up. Each note costs one short turn.",
    ))
    .initial_value(extraction_on(doc))
    .interact()?;
    set_extraction(doc, on);
    Ok(())
}

fn advanced(doc: &mut DocumentMut) -> io::Result<()> {
    let numbers = [
        (
            "refresh_interval_seconds",
            "Refresh interval (seconds)",
            "Seconds after a fetch when a record is fetched again. 0 never fetches it again.",
            format!("{} (default)", defaults::REFRESH_INTERVAL_SECONDS),
        ),
        (
            "expiry_interval_seconds",
            "Expiry interval (seconds)",
            "Seconds after its last write or read when a file leaves the mount. 0 keeps each file.",
            format!("{} (default)", defaults::EXPIRY_INTERVAL_SECONDS),
        ),
        (
            "cache_max_bytes",
            "Cache max size (bytes)",
            "The most the cache holds. The minimum is 10000000 (10 MB).",
            format!("{} (default)", defaults::CACHE_MAX_BYTES),
        ),
    ];
    for (key, label, help, unset) in numbers {
        let current = text_at(doc, &[key]);
        ask_text(doc, label, help, current, &unset, move |doc, n| {
            let n = whole(n)?;
            if n.is_some_and(|n| n < 0) {
                return Err("expected a whole number, 0 or more".to_string());
            }
            set_at(doc, &[key], n.map(Into::into));
            problem_at(doc, key)
        })?;
    }
    Ok(())
}

/// One source as the wizard edits it: its kind, its name, and its whole table
/// but its `kind` key, the keys that every source has included.
#[derive(Clone, Default)]
struct Source {
    kind: String,
    name: String,
    keys: Map<String, Value>,
}

/// Ask the questions of the source `was`, or of a new source, and write it
/// into the document.
fn source(doc: &mut DocumentMut, was: Option<(String, String)>) -> io::Result<()> {
    let mut source = match &was {
        Some((kind, name)) => read_source(doc, kind, name),
        None => Source {
            kind: AnySourceConfig::KINDS
                .first()
                .copied()
                .unwrap_or_default()
                .to_string(),
            ..Source::default()
        },
    };
    let mut kinds = select(header(
        "Kind",
        "What this source mounts. Each kind has its own keys.",
    ))
    .initial_value(source.kind.clone());
    for kind in AnySourceConfig::KINDS {
        kinds = kinds.item(kind.to_string(), kind, "");
    }
    let kind = answer(
        &mut source,
        || kinds.interact(),
        |source, kind| {
            set_kind(source, kind);
            Ok(())
        },
    )?;
    let taken: Vec<String> = sources(doc)
        .into_iter()
        .filter(|other| Some(other) != was.as_ref())
        .map(|(_, name)| name)
        .collect();
    let current = Some(source.name.clone()).filter(|name| !name.is_empty());
    ask_text(
        &mut source,
        "Name",
        "The folder below the mount point that the source shows at.",
        current,
        "(required)",
        move |source, name| {
            let name = name.ok_or("name is required")?;
            validate_name(&name).map_err(|error| error.to_string())?;
            if taken.contains(&name) {
                return Err(format!(
                    "another source is named {name:?}; each source needs its own name"
                ));
            }
            source.name = name;
            Ok(())
        },
    )?;

    let schema = AnySourceConfig::schema(&kind).unwrap_or(Value::Null);
    let (extra, basic): (Vec<Field>, Vec<Field>) = fields(&schema)
        .into_iter()
        .partition(|field| field.advanced);
    keys(&mut source, "", &basic)?;
    customize(&mut source, &extra)?;
    write_source(doc, was.as_ref(), &source);
    Ok(())
}

/// The gate in front of what most sources leave alone. A No unsets each answer
/// behind it, which is what declining to customize promises.
fn customize(source: &mut Source, extra: &[Field]) -> io::Result<()> {
    let behind: Vec<&str> = COMMON_KEYS
        .into_iter()
        .chain(extra.iter().map(|field| field.key.as_str()))
        .collect();
    let customized = behind.iter().any(|key| source.keys.contains_key(*key));
    let yes = confirm(header(
        "Customize this source?",
        "A description, caching, or the advanced keys of the kind. No keeps the defaults.",
    ))
    .initial_value(customized)
    .interact()?;
    if !yes {
        for key in behind {
            source.keys.remove(key);
        }
        return Ok(());
    }
    let description = get(&source.keys, "description")
        .and_then(Value::as_str)
        .map(str::to_string);
    ask_text(
        source,
        "Description",
        "What this source holds, in a few words.",
        description,
        "(none)",
        |source, text| {
            set(&mut source.keys, "description", text.map(Value::String));
            Ok(())
        },
    )?;
    let intervals = [
        (
            "refresh_interval_seconds",
            "Refresh interval (seconds)",
            "Seconds after a fetch when this source's records are fetched again. Blank uses the mount's; 0 never fetches them again.",
        ),
        (
            "expiry_interval_seconds",
            "Expiry interval (seconds)",
            "Seconds after its last write or read when a file of this source leaves the mount. Blank uses the mount's; 0 keeps each file.",
        ),
    ];
    for (key, label, help) in intervals {
        let current = get(&source.keys, key).and_then(|value| shown(&Shape::Number, value));
        ask_text(
            source,
            label,
            help,
            current,
            "(the mount's)",
            move |source, n| {
                set(&mut source.keys, key, whole(n)?.map(Value::from));
                check_key(source, key)
            },
        )?;
    }
    keys(source, "", extra)
}

/// The questions for `asks`, the keys of `source` at `prefix`.
fn keys(source: &mut Source, prefix: &str, asks: &[Field]) -> io::Result<()> {
    for field in asks {
        let path = if prefix.is_empty() {
            field.key.clone()
        } else {
            format!("{prefix}.{}", field.key)
        };
        let current = get(&source.keys, &path).cloned();
        match &field.shape {
            Shape::Text | Shape::Number | Shape::Texts => {
                let (shape, title, required) =
                    (field.shape.clone(), field.title.clone(), field.required);
                let placeholder = if required { "(required)" } else { "" };
                ask_text(
                    source,
                    &field.title,
                    &field.help,
                    current.as_ref().and_then(|value| shown(&shape, value)),
                    placeholder,
                    move |source, text| {
                        if text.is_none() && required {
                            return Err(format!("{title} is required"));
                        }
                        let value = text.map(|text| value_of(&shape, &text)).transpose()?;
                        set(&mut source.keys, &path, value);
                        check_key(source, &path)
                    },
                )?;
            }
            Shape::Flag => {
                let was = current.as_ref().and_then(Value::as_bool);
                let mut prompt =
                    confirm(header(&field.title, &field.help)).initial_value(was.unwrap_or(false));
                answer(
                    source,
                    || prompt.interact(),
                    |source, yes| {
                        // An unset flag is false: a No leaves it unset.
                        if was == Some(yes) || (was.is_none() && !yes) {
                            return Ok(());
                        }
                        set(&mut source.keys, &path, Some(Value::Bool(yes)));
                        check_key(source, &path)
                    },
                )?;
            }
            Shape::Choice { options, hints } => {
                let mut prompt = select(header(&field.title, &field.help))
                    .initial_value(current.as_ref().and_then(Value::as_str).map(str::to_string));
                if !field.required {
                    prompt = prompt.item(None, "default", "");
                }
                for option in options {
                    prompt = prompt.item(Some(option.clone()), option, hint(hints, option));
                }
                answer(
                    source,
                    || prompt.interact(),
                    |source, chosen| {
                        set(&mut source.keys, &path, chosen.map(Value::String));
                        check_key(source, &path)
                    },
                )?;
            }
            Shape::Table(inner) => keys(source, &path, inner)?,
            Shape::Switch(inner) => switched(source, field, &path, inner)?,
            Shape::Variants {
                variants,
                default,
                suggested,
            } => {
                let was = current.as_ref().and_then(variant_of).map(str::to_string);
                let mut prompt = select(header(&field.title, &field.help));
                if let Some(initial) = initial_variant(&was, suggested, default) {
                    prompt = prompt.initial_value(initial);
                }
                for variant in variants {
                    prompt = prompt.item(variant.name.clone(), &variant.name, &variant.help);
                }
                let chosen = answer(
                    source,
                    || prompt.interact(),
                    |source, chosen| {
                        // The variant in effect keeps its answers.
                        if was.as_ref().or(default.as_ref()) == Some(&chosen) {
                            return Ok(());
                        }
                        let table = Map::from_iter([(chosen, Value::Object(Map::new()))]);
                        set(&mut source.keys, &path, Some(Value::Object(table)));
                        Ok(())
                    },
                )?;
                if let Some(variant) = variants.iter().find(|variant| variant.name == chosen) {
                    keys(source, &format!("{path}.{chosen}"), &variant.fields)?;
                }
            }
            Shape::Entries(inner) => entries(source, field, &path, inner)?,
        }
    }
    Ok(())
}

/// Yes or no for the table at `path`, then its keys on a yes.
fn switched(source: &mut Source, field: &Field, path: &str, inner: &[Field]) -> io::Result<()> {
    let on = confirm(header(&format!("{}?", field.title), &field.help))
        .initial_value(get(&source.keys, path).is_some())
        .interact()?;
    switch(&mut source.keys, path, on);
    if on {
        keys(source, path, inner)?;
    }
    Ok(())
}

/// Each entry of a list of tables, then the offer to add one more.
fn entries(source: &mut Source, field: &Field, path: &str, inner: &[Field]) -> io::Result<()> {
    let count = |source: &Source| {
        get(&source.keys, path)
            .and_then(Value::as_array)
            .map_or(0, Vec::len)
    };
    for j in 0..count(source) {
        log::step(format!("{} {}", field.title, j + 1))?;
        keys(source, &format!("{path}.{j}"), inner)?;
    }
    loop {
        // The title of a list names one entry: "Condition", "Prefetch rule".
        // shortcut: always "a"; write "an" when a title starts with a vowel sound.
        let item = field.title.to_lowercase();
        let offer = if count(source) == 0 {
            format!("Add a {item}?")
        } else {
            format!("Add another {item}?")
        };
        if !confirm(header(&offer, &field.help))
            .initial_value(false)
            .interact()?
        {
            return Ok(());
        }
        let mut items = get(&source.keys, path)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        items.push(Value::Object(Map::new()));
        let at = items.len() - 1;
        set(&mut source.keys, path, Some(Value::Array(items)));
        keys(source, &format!("{path}.{at}"), inner)?;
    }
}

// -- one answer ---------------------------------------------------------------

/// The variant that a form selects first: the one that the source has, then
/// the one that the schema suggests, then the default.
fn initial_variant(
    was: &Option<String>,
    suggested: &Option<String>,
    default: &Option<String>,
) -> Option<String> {
    was.clone()
        .or_else(|| suggested.clone())
        .or_else(|| default.clone())
}

/// Ask for text until `apply` takes it, and keep what it sets. Enter keeps
/// `current`; `-` clears it. With no current value, `unset` is the
/// placeholder.
fn ask_text<S: Clone + 'static>(
    state: &mut S,
    label: &str,
    help: &str,
    current: Option<String>,
    unset: &str,
    apply: impl Fn(&mut S, Option<String>) -> Checked + Clone + 'static,
) -> io::Result<()> {
    let read = |typed: &str| match typed.trim() {
        "" | "-" => None,
        typed => Some(typed.to_string()),
    };
    let mut prompt = input(header(label, help)).required(false);
    prompt = match &current {
        Some(current) => prompt
            .default_input(current)
            .placeholder(&format!("{current}  (Enter keeps it; type - to remove it)")),
        None => prompt.placeholder(unset),
    };
    let base = state.clone();
    let validate = apply.clone();
    let typed: String = prompt
        .validate(move |typed: &String| validate(&mut base.clone(), read(typed)))
        .interact()?;
    let mut next = state.clone();
    if apply(&mut next, read(&typed)).is_ok() {
        *state = next;
    }
    Ok(())
}

/// Ask through `ask` until `apply` takes the answer, and keep what it sets.
fn answer<S: Clone, T: Clone>(
    state: &mut S,
    mut ask: impl FnMut() -> io::Result<T>,
    apply: impl Fn(&mut S, T) -> Checked,
) -> io::Result<T> {
    loop {
        let chosen = ask()?;
        let mut next = state.clone();
        match apply(&mut next, chosen.clone()) {
            Ok(()) => {
                *state = next;
                return Ok(chosen);
            }
            Err(message) => log::error(message)?,
        }
    }
}

/// What the kind refuses at `path` of `source`, once it is answered. A key that
/// is still missing, or a rule between keys, is not this answer's fault: Save
/// shows it.
fn check_key(source: &Source, path: &str) -> Checked {
    let templated = get(&source.keys, path)
        .and_then(Value::as_str)
        .is_some_and(stash_config::template::holds_variable);
    if templated {
        return Ok(());
    }
    let Err(error) = AnySourceConfig::read(&source.kind, &source.keys) else {
        return Ok(());
    };
    // Serde writes `prefetch[0].from` for the path that the wizard writes
    // `prefetch.0.from`.
    let at = error.path.replace('[', ".").replace(']', "");
    if error.missing || !(at == path || at.starts_with(&format!("{path}."))) {
        return Ok(());
    }
    Err(error.message)
}

/// What the parser refuses at `path`, the path of one top-level value. Each
/// of its messages starts with the path at fault.
fn problem_at(doc: &DocumentMut, path: &str) -> Checked {
    match load_config_str(&doc.to_string(), &Default::default()) {
        Err(ConfigError::Validation(problems)) => problems
            .into_iter()
            .find(|problem| problem.starts_with(path))
            .map_or(Ok(()), Err),
        _ => Ok(()),
    }
}

fn header(label: &str, help: &str) -> String {
    if help.is_empty() {
        label.to_string()
    } else {
        format!("{label}\n{DIM}{help}{DIM:#}")
    }
}

// -- the document ---------------------------------------------------------------

/// The table at `path`, when each part of the path is a table.
fn table_ref<'d>(doc: &'d DocumentMut, path: &[&str]) -> Option<&'d dyn TableLike> {
    let mut table: &dyn TableLike = doc.as_table();
    for part in path {
        table = table.get(part)?.as_table_like()?;
    }
    Some(table)
}

/// The table at `path`, made where it is missing. `None` when a value that is
/// not a table is in the way.
fn table_at<'d>(doc: &'d mut DocumentMut, path: &[&str]) -> Option<&'d mut dyn TableLike> {
    let mut table: &mut dyn TableLike = doc.as_table_mut();
    for part in path {
        table = table
            .entry(part)
            .or_insert_with(|| {
                // A table that holds only tables writes no header of its own.
                let mut table = Table::new();
                table.set_implicit(true);
                Item::Table(table)
            })
            .as_table_like_mut()?;
    }
    Some(table)
}

/// The value at `path`, as the question shows it.
fn text_at(doc: &DocumentMut, path: &[&str]) -> Option<String> {
    let (key, parents) = path.split_last()?;
    let value = table_ref(doc, parents)?.get(key)?.as_value()?;
    match value {
        toml_edit::Value::String(text) => Some(text.value().clone()),
        other => Some(other.to_string().trim().to_string()),
    }
}

/// Set the value at `path`; `None` removes it.
fn set_at(doc: &mut DocumentMut, path: &[&str], value: Option<toml_edit::Value>) {
    let Some((key, parents)) = path.split_last() else {
        return;
    };
    let Some(table) = table_at(doc, parents) else {
        return;
    };
    match value {
        Some(value) => {
            table.insert(key, Item::Value(value));
        }
        None => {
            table.remove(key);
        }
    }
}

/// Each source of the document, as its kind and its name, in the order of the
/// file.
fn sources(doc: &DocumentMut) -> Vec<(String, String)> {
    let Some(table) = table_ref(doc, &["sources"]) else {
        return Vec::new();
    };
    table
        .iter()
        .filter_map(|(name, item)| {
            let kind = item.as_table_like()?.get("kind").and_then(Item::as_str);
            Some((kind.unwrap_or_default().to_string(), name.to_string()))
        })
        .collect()
}

fn read_source(doc: &DocumentMut, kind: &str, name: &str) -> Source {
    let keys = table_ref(doc, &["sources"])
        .and_then(|table| table.get(name))
        .and_then(item_json);
    let mut keys = match keys {
        Some(Value::Object(keys)) => keys,
        _ => Map::new(),
    };
    keys.remove("kind");
    Source {
        kind: kind.to_string(),
        name: name.to_string(),
        keys,
    }
}

/// Write `source` into the document, in place of `was`. A source whose kind
/// stays keeps its table and the comments in it: only each key that changed is
/// written again, and each key that is gone is removed.
fn write_source(doc: &mut DocumentMut, was: Option<&(String, String)>, source: &Source) {
    let old = was.and_then(|(kind, name)| {
        let item = table_at(doc, &["sources"])?.remove(name)?;
        (*kind == source.kind).then_some(item)
    });
    let mut item = old.unwrap_or_else(|| {
        let mut table = Table::new();
        table.insert("kind", toml_edit::value(source.kind.as_str()));
        Item::Table(table)
    });
    if let Some(table) = item.as_table_like_mut() {
        let gone: Vec<String> = table
            .iter()
            .map(|(key, _)| key.to_string())
            .filter(|key| key != "kind" && !source.keys.contains_key(key))
            .collect();
        for key in gone {
            table.remove(&key);
        }
        for (key, value) in &source.keys {
            if table.get(key).and_then(item_json).as_ref() != Some(value) {
                table.insert(key, Item::Value(toml_value(value)));
            }
        }
    }
    if let Some(table) = table_at(doc, &["sources"]) {
        table.insert(&source.name, item);
    }
}

/// The name of each harness in `harnesses`.
fn harness_types(doc: &DocumentMut) -> Vec<String> {
    doc.get("harnesses")
        .and_then(Item::as_array)
        .map_or_else(Vec::new, |items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
}

/// Set `harnesses`, or remove it for none. The same harnesses leave the key as
/// it is written.
fn set_harnesses(doc: &mut DocumentMut, kinds: &[String]) {
    if harness_types(doc) == kinds {
        return;
    }
    if kinds.is_empty() {
        doc.remove("harnesses");
        return;
    }
    let names: Array = kinds.iter().map(String::as_str).collect();
    doc.insert("harnesses", toml_edit::value(names));
}

/// Whether the mount asks its agents for notes.
fn extraction_on(doc: &DocumentMut) -> bool {
    table_ref(doc, &["extraction"])
        .and_then(|extraction| extraction.get("enabled"))
        .and_then(Item::as_bool)
        .unwrap_or(false)
}

/// Turn the note requests on with `enabled = true` in `[extraction]`, or off
/// with no table. A document that has the answer stays as it is written.
fn set_extraction(doc: &mut DocumentMut, on: bool) {
    if on == extraction_on(doc) {
        return;
    }
    if on {
        let mut extraction = Table::new();
        extraction.insert("enabled", toml_edit::value(true));
        doc.insert("extraction", Item::Table(extraction));
    } else {
        doc.remove("extraction");
    }
}

/// `item` as a JSON value, as serde reads it: a datetime as its text.
fn item_json(item: &Item) -> Option<Value> {
    match item {
        Item::None => None,
        Item::Value(value) => value_json(value),
        Item::Table(table) => Some(table_json(table)),
        Item::ArrayOfTables(tables) => Some(Value::Array(
            tables.iter().map(|table| table_json(table)).collect(),
        )),
    }
}

fn table_json(table: &dyn TableLike) -> Value {
    Value::Object(
        table
            .iter()
            .filter_map(|(key, item)| Some((key.to_string(), item_json(item)?)))
            .collect(),
    )
}

fn value_json(value: &toml_edit::Value) -> Option<Value> {
    Some(match value {
        toml_edit::Value::String(text) => Value::String(text.value().clone()),
        toml_edit::Value::Integer(n) => Value::from(*n.value()),
        toml_edit::Value::Float(n) => Value::from(*n.value()),
        toml_edit::Value::Boolean(flag) => Value::Bool(*flag.value()),
        toml_edit::Value::Datetime(time) => Value::String(time.value().to_string()),
        toml_edit::Value::Array(items) => {
            Value::Array(items.iter().filter_map(value_json).collect())
        }
        toml_edit::Value::InlineTable(table) => table_json(table),
    })
}

/// `value` as TOML: a table is written inline.
fn toml_value(value: &Value) -> toml_edit::Value {
    match value {
        Value::Bool(flag) => (*flag).into(),
        Value::Number(n) => match n.as_i64() {
            Some(n) => n.into(),
            None => n.as_f64().unwrap_or_default().into(),
        },
        Value::String(text) => text.as_str().into(),
        Value::Array(items) => Array::from_iter(items.iter().map(toml_value)).into(),
        Value::Object(table) => InlineTable::from_iter(
            table
                .iter()
                .map(|(key, value)| (key.as_str(), toml_value(value))),
        )
        .into(),
        // TOML has no null, and no question writes one.
        Value::Null => "".into(),
    }
}

// -- one source -----------------------------------------------------------------

/// The value at the dotted `path` among `keys`, for example `auth.bearer.env`.
/// A number is an index into a list, as in `prefetch.0.from`.
fn get<'k>(keys: &'k Map<String, Value>, path: &str) -> Option<&'k Value> {
    let mut parts = path.split('.');
    let first = keys.get(parts.next()?)?;
    parts.try_fold(first, |value, part| match value {
        Value::Array(items) => items.get(part.parse::<usize>().ok()?),
        other => other.get(part),
    })
}

/// Set the value at the dotted `path`, making each table on the way. `None`
/// removes only that key. A table that it leaves empty stays, because an empty
/// table can name the chosen variant, as `auth = { bearer = {} }`.
fn set(keys: &mut Map<String, Value>, path: &str, value: Option<Value>) {
    let parts: Vec<&str> = path.split('.').collect();
    set_in(keys, &parts, value);
}

fn set_in(table: &mut Map<String, Value>, parts: &[&str], value: Option<Value>) {
    let Some((first, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        match value {
            Some(value) => {
                table.insert((*first).to_string(), value);
            }
            None => {
                table.remove(*first);
            }
        }
        return;
    }
    let holds_keys = table
        .get(*first)
        .is_some_and(|child| child.is_object() || child.is_array());
    if value.is_none() && !holds_keys {
        return;
    }
    let child = table
        .entry((*first).to_string())
        .or_insert_with(|| Value::Object(Map::new()));
    match child {
        Value::Array(items) => set_in_list(items, rest, value),
        Value::Object(child_table) => set_in(child_table, rest, value),
        other => {
            *other = Value::Object(Map::new());
            if let Value::Object(child_table) = other {
                set_in(child_table, rest, value);
            }
        }
    }
}

/// Turn the table at `path` on, keeping what it holds, or off. Off also removes
/// the table around it when that is left empty, as `write = {}`: an absent table
/// is its default.
fn switch(keys: &mut Map<String, Value>, path: &str, on: bool) {
    if on {
        if get(keys, path).is_none() {
            set(keys, path, Some(Value::Object(Map::new())));
        }
        return;
    }
    set(keys, path, None);
    if let Some((parent, _)) = path.rsplit_once('.')
        && get(keys, parent)
            .and_then(Value::as_object)
            .is_some_and(Map::is_empty)
    {
        set(keys, parent, None);
    }
}

/// `parts` starts with an index into `items`.
fn set_in_list(items: &mut [Value], parts: &[&str], value: Option<Value>) {
    let Some((index, rest)) = parts.split_first() else {
        return;
    };
    let Some(item) = index.parse::<usize>().ok().and_then(|i| items.get_mut(i)) else {
        return;
    };
    match (item, rest.is_empty()) {
        (item, true) => *item = value.unwrap_or_else(|| Value::Object(Map::new())),
        (Value::Object(table), false) => set_in(table, rest, value),
        _ => {}
    }
}

/// A new kind keeps only the keys that every source has: a kind's keys mean
/// nothing to another kind.
fn set_kind(source: &mut Source, kind: String) {
    if source.kind != kind {
        source
            .keys
            .retain(|key, _| COMMON_KEYS.contains(&key.as_str()));
        source.kind = kind;
    }
}

/// The one key of a variant table, `auth = { bearer = {...} }`.
fn variant_of(table: &Value) -> Option<&str> {
    table.as_object()?.keys().next().map(String::as_str)
}

fn hint<'h>(hints: &'h [(String, String)], option: &str) -> &'h str {
    hints
        .iter()
        .find(|(known, _)| known == option)
        .map_or("", |(_, hint)| hint)
}

/// A key's value as its question shows it.
fn shown(shape: &Shape, value: &Value) -> Option<String> {
    match shape {
        Shape::Texts => {
            let items: Vec<&str> = value.as_array()?.iter().filter_map(Value::as_str).collect();
            Some(items.join(", "))
        }
        Shape::Number => value.as_i64().map(|n| n.to_string()),
        _ => value.as_str().map(str::to_string),
    }
}

/// What was typed, as the value of a key of this shape.
fn value_of(shape: &Shape, text: &str) -> Result<Value, String> {
    match shape {
        Shape::Number => whole(Some(text.to_string())).map(Value::from),
        Shape::Texts => Ok(Value::from(
            text.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .collect::<Vec<_>>(),
        )),
        _ => Ok(Value::String(text.to_string())),
    }
}

fn whole(text: Option<String>) -> Result<Option<i64>, String> {
    text.map(|text| {
        text.parse()
            .map_err(|_| "expected a whole number".to_string())
    })
    .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ARN: &str =
        "arn:aws:bedrock-agentcore:us-east-1:123456789012:memory/team-memory-abcdefghij";

    fn memory(name: &str) -> Source {
        Source {
            kind: "agentcore-memory".into(),
            name: name.into(),
            keys: Map::from_iter([
                ("arn".to_string(), json!(ARN)),
                ("auth".to_string(), json!({ "sigv4": {} })),
            ]),
        }
    }

    fn scratch_home(tag: &str) -> (std::path::PathBuf, StashHome) {
        let scratch =
            std::env::temp_dir().join(format!("stash-configure-{tag}-{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let home = StashHome::new(scratch.join(".stash")).unwrap();
        (scratch, home)
    }

    #[test]
    fn a_bad_value_is_refused_at_its_key_and_a_key_still_missing_is_not() {
        let mut source = memory("team");
        set(&mut source.keys, "region", Some(json!("US-EAST-1")));
        let refused = check_key(&source, "region").unwrap_err();
        assert!(refused.contains("is not a region"), "{refused}");

        let mut unfinished = Source {
            keys: Map::new(),
            ..memory("team")
        };
        set(
            &mut unfinished.keys,
            "namespaces",
            Some(json!(["/actor/alice/*"])),
        );
        assert_eq!(
            check_key(&unfinished, "namespaces"),
            Ok(()),
            "the ARN that is still missing is not the fault of this answer"
        );
    }

    #[test]
    fn a_rule_between_keys_is_not_held_at_one_answer_and_save_refuses_it() {
        let mut source = memory("team");
        set(
            &mut source.keys,
            "auth",
            Some(json!({ "bearer": { "env": "TOKEN" } })),
        );
        assert_eq!(check_key(&source, "auth.bearer.env"), Ok(()));

        let mut doc = new_config();
        write_source(&mut doc, None, &source);
        let (scratch, home) = scratch_home("rule");
        let file = scratch.join("stash.toml");
        let refused = save(&doc, &file, &home).unwrap_err();
        assert!(refused.contains("SigV4"), "{refused}");
        assert!(!file.exists());
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn each_write_is_a_yes_or_no_then_its_keys_and_a_notes_write_alone_keeps_only_notes() {
        let writes = |kind: &str| {
            let schema = AnySourceConfig::schema(kind).unwrap();
            let write = fields(&schema).into_iter().find(|f| f.key == "write");
            let Some(Shape::Table(writes)) = write.map(|f| f.shape) else {
                panic!("{kind}: write is a table");
            };
            writes
                .into_iter()
                .map(|field| {
                    let Shape::Switch(inner) = field.shape else {
                        panic!("{kind}: {} is a yes or no", field.key);
                    };
                    let inner: Vec<(String, bool)> =
                        inner.into_iter().map(|f| (f.key, f.required)).collect();
                    (field.title, inner)
                })
                .collect::<Vec<_>>()
        };
        let asks = |title: &str, inner: &[(&str, bool)]| {
            let inner = inner
                .iter()
                .map(|(key, required)| (key.to_string(), *required));
            (title.to_string(), inner.collect::<Vec<_>>())
        };
        assert_eq!(
            writes("agentcore-memory"),
            [
                asks("Write notes", &[("namespace", true)]),
                asks("Write trajectory", &[("actor", true)])
            ]
        );
        assert_eq!(writes("plugin"), [asks("Write trajectory", &[])]);

        let mut source = memory("team");
        switch(&mut source.keys, "write.notes", true);
        set(
            &mut source.keys,
            "write.notes.namespace",
            Some(json!("/notes/alice/")),
        );
        assert_eq!(check_key(&source, "write.notes.namespace"), Ok(()));
        let mut doc = new_config();
        write_source(&mut doc, None, &source);
        let (scratch, home) = scratch_home("notes-only");
        let saved = save(&doc, &scratch.join("stash.toml"), &home);
        std::fs::remove_dir_all(&scratch).unwrap();

        assert_eq!(saved, Ok(()));
        let config = load_config_str(&doc.to_string(), &Default::default()).unwrap();
        let team = &config.sources[0].config;
        use stash_backend::WriteBack;
        assert!(team.writes(WriteBack::Notes) && !team.writes(WriteBack::Trajectory));
    }

    #[test]
    fn a_yes_keeps_what_the_write_holds_and_a_no_leaves_no_empty_write_table() {
        let mut keys = Map::new();
        switch(&mut keys, "write.trajectory", true);
        assert_eq!(get(&keys, "write"), Some(&json!({ "trajectory": {} })));
        set(&mut keys, "write.trajectory.actor", Some(json!("alice")));
        switch(&mut keys, "write.notes", true);
        switch(&mut keys, "write.trajectory", true);
        assert_eq!(get(&keys, "write.trajectory.actor"), Some(&json!("alice")));

        switch(&mut keys, "write.trajectory", false);
        assert_eq!(get(&keys, "write"), Some(&json!({ "notes": {} })));
        switch(&mut keys, "write.notes", false);
        assert_eq!(keys, Map::new(), "no write is no write table");
    }

    #[test]
    fn a_bad_notes_namespace_is_refused_at_its_question() {
        let mut source = memory("team");
        set(
            &mut source.keys,
            "write.notes.namespace",
            Some(json!("/notes/*")),
        );
        let refused = check_key(&source, "write.notes.namespace").unwrap_err();
        assert!(refused.contains("is not a notes namespace"), "{refused}");

        set(
            &mut source.keys,
            "write.notes.namespace",
            Some(json!("/notes/${user}/")),
        );
        assert_eq!(
            check_key(&source, "write.notes.namespace"),
            Ok(()),
            "bind checks the value of a template variable"
        );
    }

    #[test]
    fn switching_a_source_to_another_kind_keeps_its_name_and_the_keys_of_every_source() {
        let mut source = memory("web");
        set(&mut source.keys, "description", Some(json!("Team notes")));
        set_kind(&mut source, "gateway.web-search".into());
        assert_eq!(source.name, "web");
        assert_eq!(
            source.keys,
            Map::from_iter([("description".to_string(), json!("Team notes"))])
        );
    }

    #[test]
    fn a_form_selects_the_variant_of_the_source_then_the_suggested_then_the_default() {
        let some = |name: &str| Some(name.to_string());
        let (bearer, sigv4, none) = (some("bearer"), some("sigv4"), some("none"));
        assert_eq!(initial_variant(&bearer, &sigv4, &none), bearer);
        assert_eq!(initial_variant(&None, &sigv4, &none), sigv4);
        assert_eq!(initial_variant(&None, &None, &none), none);
    }

    #[test]
    fn a_list_is_typed_comma_separated_and_shown_the_same_way() {
        let value = value_of(&Shape::Texts, "/actor/alice/*, /actor/bob/*").unwrap();
        assert_eq!(value, json!(["/actor/alice/*", "/actor/bob/*"]));
        assert_eq!(
            shown(&Shape::Texts, &value).as_deref(),
            Some("/actor/alice/*, /actor/bob/*")
        );
    }

    #[test]
    fn a_config_with_a_template_variable_saves_and_opens_again() {
        let (scratch, home) = scratch_home("templated");
        let path = scratch.join("stash.toml");
        let mut doc = new_config();
        let mut team = memory("team");
        set(
            &mut team.keys,
            "write.notes.namespace",
            Some(json!("/notes/${user}/")),
        );
        write_source(&mut doc, None, &team);

        save(&doc, &path, &home).expect("save checks a template as create does");
        assert!(load_existing(&path).unwrap().is_some());
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn a_new_config_needs_only_a_memory_with_a_name_an_arn_and_its_auth_to_be_one_create_accepts() {
        let mut doc = new_config();
        write_source(&mut doc, None, &memory("team"));
        assert!(doc.to_string().starts_with("version = 1\n"), "{doc}");
        assert!(
            doc.to_string()
                .contains("[sources.team]\nkind = \"agentcore-memory\"\n"),
            "{doc}"
        );
        let (scratch, home) = scratch_home("new");

        stash_daemon::configuration::parse(&home, &doc.to_string())
            .expect("the wizard's starting point plus one source is a valid config");
        std::fs::remove_dir_all(&scratch).unwrap();
    }

    #[test]
    fn an_edit_keeps_the_comments_and_the_keys_that_it_does_not_change() {
        let text = format!(
            "# The team's mount.\nversion = 1\nmount_point = \"/tmp/stash\" # shared\n\n\
             [sources.team]\nkind = \"agentcore-memory\"\n# Ask Alice before you change this.\n\
             arn = \"{ARN}\"\nnamespaces = [\"/actor/alice/*\"] # hers only\n"
        );
        let mut doc: DocumentMut = text.parse().unwrap();
        let was = ("agentcore-memory".to_string(), "team".to_string());
        let mut source = read_source(&doc, &was.0, &was.1);
        assert!(
            !source.keys.contains_key("kind"),
            "the form does not ask for `kind`"
        );
        set(&mut source.keys, "description", Some(json!("Team notes")));
        source.name = "notes".into();

        write_source(&mut doc, Some(&was), &source);

        let written = doc.to_string();
        for kept in [
            "# The team's mount.",
            "# shared",
            "# Ask Alice before you change this.",
            "# hers only",
            "[sources.notes]\nkind = \"agentcore-memory\"",
            "description = \"Team notes\"",
        ] {
            assert!(written.contains(kept), "{kept:?} is not in:\n{written}");
        }
        assert!(!written.contains(".team]"), "{written}");
        assert_eq!(
            sources(&doc),
            [("agentcore-memory".to_string(), "notes".to_string())]
        );
    }

    #[test]
    fn harnesses_are_one_list_or_none() {
        let mut doc = new_config();
        assert_eq!(harness_types(&doc), ["claude"]);
        assert!(
            doc.to_string().contains("harnesses = [\"claude\"]\n"),
            "{doc}"
        );

        set_harnesses(&mut doc, &["claude".into(), "kiro".into()]);
        assert_eq!(harness_types(&doc), ["claude", "kiro"]);
        assert!(
            doc.to_string()
                .contains("harnesses = [\"claude\", \"kiro\"]\n"),
            "{doc}"
        );

        set_harnesses(&mut doc, &[]);
        assert!(harness_types(&doc).is_empty());
        assert!(!doc.to_string().contains("harness"), "{doc}");
    }

    #[test]
    fn set_extraction_turns_the_note_requests_on_and_off() {
        let mut doc = new_config();
        assert!(!extraction_on(&doc));
        set_extraction(&mut doc, true);
        assert!(
            doc.to_string().contains("[extraction]\nenabled = true\n"),
            "{doc}"
        );
        assert!(
            load_config_str(&doc.to_string(), &Default::default())
                .unwrap()
                .extracts()
        );

        set_extraction(&mut doc, false);
        assert!(!doc.to_string().contains("extraction"), "{doc}");
    }

    #[test]
    fn a_mount_point_and_save_refuse_a_tilde_or_a_relative_path_and_write_no_file() {
        let (scratch, home) = scratch_home("refused");
        let file = scratch.join("stash.toml");
        for typed in ["~/c", "c/d"] {
            let mut doc = new_config();
            set_at(&mut doc, &["mount_point"], Some(typed.into()));
            let error = problem_at(&doc, "mount_point").unwrap_err();
            assert_eq!(
                error,
                format!(
                    "mount_point must be an absolute path with no ~ in it; Stash \
                     does not expand ~ or resolve a relative path, so give an absolute path, \
                     got: {typed}"
                )
            );

            let refused = save(&doc, &file, &home).unwrap_err();
            assert!(
                refused.contains("absolute path with no ~ in it"),
                "{refused}"
            );
            assert!(!file.exists(), "{typed}: {}", file.display());
        }
        std::fs::remove_dir_all(&scratch).unwrap();
    }
}
