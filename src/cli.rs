//! Dependency-free command-line parsing and output for `theosctl`.
//!
//! The CLI never reads configuration files or re-implements validation. It
//! calls the public D-Bus service through [`SessionClient`] and formats the
//! answers, keeping the daemon the single source of truth.

use std::collections::BTreeMap;
use std::process::ExitCode;

use futures_util::StreamExt;
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue, json};
use zbus::MessageStream;

use crate::dbus::{
    ClientError, ConfigChange, SessionClient, Snapshot, WireMap, mutation_options,
    value_from_variant,
};
use crate::path::{ConfigPath, Namespace};
use crate::value::Value;

/// Top-level usage shown by `--help` and by usage errors.
pub const USAGE: &str = "\
Usage:
  theosctl [OPTIONS] <COMMAND> [ARGS]

Commands:
  get <path>                         Read one effective value
  get <namespace> --all              Read every value in a namespace
  get <namespace> --fields <list>    Read selected fields (comma-separated)
  set <path> <value> [OPTIONS]       Apply a validated mutation
  reset <path> [OPTIONS]             Remove an override
  schema show <namespace>            Read a namespace schema
  config reload                      Reread user config and shipped schemas
  config flush                       Request immediate persistence
  status                             Show instance, revision and persistence state
  watch [namespace]                  Print live ConfigChanged events
  help [command]                     Show detailed help
  version                            Show version information

Options:
  --json                             Emit machine-readable output
  --expected-revision <N>            Require a namespace revision (set/reset)
  --wait-durable                     Wait for persistence (set/reset)
  -h, --help                         Show help
  -V, --version                      Show version

Exit codes:
  0  success
  1  service or operation failure
  2  usage error

Use `theosctl help get` for command details.";

/// Parsed command and global options.
#[derive(Clone, Debug, PartialEq)]
pub struct Args {
    pub json: bool,
    pub command: Command,
}

/// One CLI command with already parsed arguments.
#[derive(Clone, Debug, PartialEq)]
pub enum Command {
    Help(Option<String>),
    Version,
    Get {
        path: String,
        all: bool,
        fields: Option<Vec<String>>,
    },
    Set {
        path: String,
        value: Value,
        expected_revision: Option<u64>,
        wait_durable: bool,
    },
    Reset {
        path: String,
        expected_revision: Option<u64>,
        wait_durable: bool,
    },
    SchemaShow {
        namespace: String,
    },
    ConfigReload,
    ConfigFlush,
    Status,
    Watch {
        namespace: Option<String>,
    },
}

/// A command-line syntax error, reported with exit code 2.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliError {
    MissingCommand,
    UnknownCommand(String),
    UnknownOption(String),
    MissingOptionValue(String),
    InvalidNumber {
        option: String,
        value: String,
    },
    InvalidValue(String),
    InvalidPath(String),
    InvalidNamespace(String),
    ArgumentCount {
        command: &'static str,
        expected: usize,
        found: usize,
    },
}

impl std::fmt::Display for CliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingCommand => write!(formatter, "missing command"),
            Self::UnknownCommand(command) => write!(formatter, "unknown command `{command}`"),
            Self::UnknownOption(option) => write!(formatter, "unknown option `{option}`"),
            Self::MissingOptionValue(option) => {
                write!(formatter, "option `{option}` requires a value")
            }
            Self::InvalidNumber { option, value } => {
                write!(
                    formatter,
                    "`{option}` expects an unsigned integer, got `{value}`"
                )
            }
            Self::InvalidValue(message) => write!(formatter, "invalid value: {message}"),
            Self::InvalidPath(path) => write!(formatter, "invalid config path `{path}`"),
            Self::InvalidNamespace(namespace) => {
                write!(formatter, "invalid namespace `{namespace}`")
            }
            Self::ArgumentCount {
                command,
                expected,
                found,
            } => write!(
                formatter,
                "`{command}` expects {expected} argument(s), found {found}"
            ),
        }
    }
}

impl std::error::Error for CliError {}

enum Token {
    Arg(String),
    Literal(String),
}

impl Token {
    fn text(&self) -> &str {
        match self {
            Self::Arg(text) | Self::Literal(text) => text,
        }
    }
}

/// Parses arguments without the program name.
///
/// Global flags are accepted before or after the command. `--` makes the
/// remaining tokens positional, so option-like values can still be passed.
pub fn parse<I, S>(args: I) -> Result<Args, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let mut json = false;
    let mut help = false;
    let mut version = false;
    let mut literal = false;
    let mut tokens = Vec::new();

    for argument in args {
        let argument = argument.into();
        if literal {
            tokens.push(Token::Literal(argument));
            continue;
        }
        match argument.as_str() {
            "--" => literal = true,
            "--json" => json = true,
            "-h" | "--help" => help = true,
            "-V" | "--version" => version = true,
            _ => tokens.push(Token::Arg(argument)),
        }
    }

    if version {
        return Ok(Args {
            json,
            command: Command::Version,
        });
    }
    if help && tokens.is_empty() {
        return Ok(Args {
            json,
            command: Command::Help(None),
        });
    }

    let command = tokens
        .first()
        .ok_or(CliError::MissingCommand)?
        .text()
        .to_string();
    if help {
        let topic = if command == "help" {
            tokens.get(1).map(|token| token.text().to_string())
        } else {
            Some(command)
        };
        return Ok(Args {
            json,
            command: Command::Help(topic),
        });
    }
    if command == "help" {
        return Ok(Args {
            json,
            command: Command::Help(tokens.get(1).map(|token| token.text().to_string())),
        });
    }

    let rest = &tokens[1..];
    let command = match command.as_str() {
        "get" => {
            let (positional, all, fields) = get_args(rest)?;
            exact_count("get", &positional, 1)?;
            if all && fields.is_some() {
                return Err(CliError::InvalidValue(
                    "--all and --fields are mutually exclusive".to_string(),
                ));
            }
            let target = &positional[0];
            if all || fields.is_some() {
                // The target is a namespace; field names are resolved relative
                // to it (e.g. `config.ui` + `panel` -> `config.ui.panel`).
                let namespace = parse_namespace(target)?;
                let fields = fields
                    .map(|names| {
                        names
                            .into_iter()
                            .map(|name| {
                                let full = format!("{namespace}.{name}");
                                parse_path(&full)?;
                                Ok(full)
                            })
                            .collect::<Result<Vec<_>, CliError>>()
                    })
                    .transpose()?;
                Command::Get {
                    path: namespace,
                    all,
                    fields,
                }
            } else {
                Command::Get {
                    path: parse_path(target)?,
                    all: false,
                    fields: None,
                }
            }
        }
        "set" => {
            let (positional, expected_revision, wait_durable) = mutation_args(rest)?;
            exact_count("set", &positional, 2)?;
            Command::Set {
                path: parse_path(&positional[0])?,
                value: parse_value(&positional[1])?,
                expected_revision,
                wait_durable,
            }
        }
        "reset" => {
            let (positional, expected_revision, wait_durable) = mutation_args(rest)?;
            exact_count("reset", &positional, 1)?;
            Command::Reset {
                path: parse_path(&positional[0])?,
                expected_revision,
                wait_durable,
            }
        }
        "schema" => {
            let positional = positional(rest)?;
            match positional.first().map(String::as_str) {
                Some("show") => {
                    exact_count("schema show", &positional[1..], 1)?;
                    Command::SchemaShow {
                        namespace: parse_namespace(&positional[1])?,
                    }
                }
                Some(other) => {
                    return Err(CliError::UnknownCommand(format!("schema {other}")));
                }
                None => return Err(CliError::MissingCommand),
            }
        }
        "config" => {
            let positional = positional(rest)?;
            match positional.first().map(String::as_str) {
                Some("reload") => {
                    exact_count("config reload", &positional[1..], 0)?;
                    Command::ConfigReload
                }
                Some("flush") => {
                    exact_count("config flush", &positional[1..], 0)?;
                    Command::ConfigFlush
                }
                Some(other) => {
                    return Err(CliError::UnknownCommand(format!("config {other}")));
                }
                None => return Err(CliError::MissingCommand),
            }
        }
        "status" => {
            exact_count("status", &positional(rest)?, 0)?;
            Command::Status
        }
        "watch" => {
            let positional = positional(rest)?;
            if positional.len() > 1 {
                return Err(CliError::ArgumentCount {
                    command: "watch",
                    expected: 1,
                    found: positional.len(),
                });
            }
            Command::Watch {
                namespace: positional
                    .first()
                    .map(|namespace| parse_namespace(namespace))
                    .transpose()?,
            }
        }
        "version" => {
            exact_count("version", &positional(rest)?, 0)?;
            Command::Version
        }
        other => return Err(CliError::UnknownCommand(other.to_string())),
    };

    Ok(Args { json, command })
}

fn positional(tokens: &[Token]) -> Result<Vec<String>, CliError> {
    let mut result = Vec::new();
    for token in tokens {
        if let Token::Arg(text) = token
            && text.starts_with('-')
        {
            return Err(CliError::UnknownOption(text.clone()));
        }
        result.push(token.text().to_string());
    }
    Ok(result)
}

fn mutation_args(tokens: &[Token]) -> Result<(Vec<String>, Option<u64>, bool), CliError> {
    let mut positional = Vec::new();
    let mut expected_revision = None;
    let mut wait_durable = false;
    let mut index = 0;

    while index < tokens.len() {
        match &tokens[index] {
            Token::Literal(text) => {
                positional.push(text.clone());
                index += 1;
            }
            Token::Arg(text) if text == "--wait-durable" => {
                wait_durable = true;
                index += 1;
            }
            Token::Arg(text) if text == "--expected-revision" => {
                let value = tokens.get(index + 1).ok_or_else(|| {
                    CliError::MissingOptionValue("--expected-revision".to_string())
                })?;
                expected_revision = Some(parse_u64("--expected-revision", value.text())?);
                index += 2;
            }
            Token::Arg(text) if text.starts_with("--expected-revision=") => {
                let value = &text["--expected-revision=".len()..];
                expected_revision = Some(parse_u64("--expected-revision", value)?);
                index += 1;
            }
            Token::Arg(text) if text.starts_with('-') => {
                return Err(CliError::UnknownOption(text.clone()));
            }
            Token::Arg(text) => {
                positional.push(text.clone());
                index += 1;
            }
        }
    }

    Ok((positional, expected_revision, wait_durable))
}

/// Parses `get` arguments: one positional target plus optional `--all` or
/// `--fields <list>` selectors. The two selectors are mutually exclusive.
#[allow(clippy::type_complexity)]
fn get_args(tokens: &[Token]) -> Result<(Vec<String>, bool, Option<Vec<String>>), CliError> {
    let mut positional = Vec::new();
    let mut all = false;
    let mut fields = None;
    let mut index = 0;

    while index < tokens.len() {
        match &tokens[index] {
            Token::Literal(text) => {
                positional.push(text.clone());
                index += 1;
            }
            Token::Arg(text) if text == "--all" => {
                all = true;
                index += 1;
            }
            Token::Arg(text) if text == "--fields" => {
                let value = tokens
                    .get(index + 1)
                    .ok_or_else(|| CliError::MissingOptionValue("--fields".to_string()))?;
                fields = Some(parse_fields(value.text())?);
                index += 2;
            }
            Token::Arg(text) if text.starts_with("--fields=") => {
                fields = Some(parse_fields(&text["--fields=".len()..])?);
                index += 1;
            }
            Token::Arg(text) if text.starts_with('-') => {
                return Err(CliError::UnknownOption(text.clone()));
            }
            Token::Arg(text) => {
                positional.push(text.clone());
                index += 1;
            }
        }
    }

    Ok((positional, all, fields))
}

/// Splits a comma-separated `--fields` list into trimmed, non-empty names.
fn parse_fields(value: &str) -> Result<Vec<String>, CliError> {
    let mut fields = Vec::new();
    for name in value.split(',') {
        let name = name.trim();
        if name.is_empty() {
            return Err(CliError::InvalidValue(
                "--fields contains an empty field name".to_string(),
            ));
        }
        fields.push(name.to_string());
    }
    Ok(fields)
}

fn exact_count(command: &'static str, values: &[String], expected: usize) -> Result<(), CliError> {
    if values.len() == expected {
        Ok(())
    } else {
        Err(CliError::ArgumentCount {
            command,
            expected,
            found: values.len(),
        })
    }
}

fn parse_u64(option: &str, value: &str) -> Result<u64, CliError> {
    value.parse::<u64>().map_err(|_| CliError::InvalidNumber {
        option: option.to_string(),
        value: value.to_string(),
    })
}

fn parse_path(text: &str) -> Result<String, CliError> {
    ConfigPath::parse(text)
        .map(|_| text.to_string())
        .map_err(|error| CliError::InvalidPath(format!("{text}: {}", error.message)))
}

fn parse_namespace(text: &str) -> Result<String, CliError> {
    Namespace::parse(text)
        .map(|_| text.to_string())
        .map_err(|error| CliError::InvalidNamespace(format!("{text}: {}", error.message)))
}

/// Parses a CLI value into a bounded configuration value.
///
/// Explicit `bool:`, `int:`, `float:`, `string:` and `json:` prefixes remove
/// ambiguity. Bare integers, booleans and JSON containers are also accepted;
/// other bare text is a string.
fn parse_value(text: &str) -> Result<Value, CliError> {
    if let Some(rest) = text.strip_prefix("bool:") {
        return match rest {
            "true" => Ok(Value::Bool(true)),
            "false" => Ok(Value::Bool(false)),
            _ => Err(CliError::InvalidValue(format!("`{rest}` is not a bool"))),
        };
    }
    if let Some(rest) = text.strip_prefix("int:") {
        return rest
            .parse::<i64>()
            .map(Value::Integer)
            .map_err(|_| CliError::InvalidValue(format!("`{rest}` is not an integer")));
    }
    if let Some(rest) = text.strip_prefix("float:") {
        return rest
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(Value::Float)
            .ok_or_else(|| CliError::InvalidValue(format!("`{rest}` is not a finite float")));
    }
    if let Some(rest) = text.strip_prefix("string:") {
        return Ok(Value::String(rest.to_string()));
    }
    if let Some(rest) = text.strip_prefix("json:") {
        return json_to_value(rest);
    }
    match text {
        "true" => return Ok(Value::Bool(true)),
        "false" => return Ok(Value::Bool(false)),
        _ => {}
    }
    if let Ok(number) = text.parse::<i64>() {
        return Ok(Value::Integer(number));
    }
    if text.starts_with('[') || text.starts_with('{') {
        return json_to_value(text);
    }
    if let Ok(number) = text.parse::<f64>()
        && number.is_finite()
        && text.contains(['.', 'e', 'E'])
    {
        return Ok(Value::Float(number));
    }
    Ok(Value::String(text.to_string()))
}

fn json_to_value(text: &str) -> Result<Value, CliError> {
    let parsed = serde_json::from_str::<JsonValue>(text)
        .map_err(|error| CliError::InvalidValue(error.to_string()))?;
    json_value_to_value(parsed)
}

fn json_value_to_value(value: JsonValue) -> Result<Value, CliError> {
    match value {
        JsonValue::Null => Err(CliError::InvalidValue(
            "null is not a configuration value".to_string(),
        )),
        JsonValue::Bool(value) => Ok(Value::Bool(value)),
        JsonValue::Number(number) => {
            if let Some(value) = number.as_i64() {
                Ok(Value::Integer(value))
            } else {
                number
                    .as_f64()
                    .filter(|value| value.is_finite())
                    .map(Value::Float)
                    .ok_or_else(|| CliError::InvalidValue("number is out of range".to_string()))
            }
        }
        JsonValue::String(value) => Ok(Value::String(value)),
        JsonValue::Array(values) => values
            .into_iter()
            .map(json_value_to_value)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        JsonValue::Object(fields) => {
            let mut result = BTreeMap::new();
            for (key, value) in fields {
                result.insert(key, json_value_to_value(value)?);
            }
            Ok(Value::Object(result))
        }
    }
}

/// Returns help for the top level or one command group.
pub fn help_text(topic: Option<&str>) -> &'static str {
    match topic {
        None => USAGE,
        Some("get") => {
            "\
Usage: theosctl get <path> [--json]
       theosctl get <namespace> --all [--json]
       theosctl get <namespace> --fields \"field1,field2,...\" [--json]

Reads one effective value and the revision that produced it. `--all` returns
every effective value in a namespace; `--fields` returns only the named fields,
resolved relative to the namespace (e.g. `config.ui` + `panel` -> the value at
`config.ui.panel`). `--all` and `--fields` are mutually exclusive and both
require a namespace, not a leaf path. `meta.*` paths are readable. The daemon
remains the authority; no configuration file is read."
        }
        Some("set") => {
            "\
Usage: theosctl set <path> <value> [--expected-revision N] [--wait-durable] [--json]

Applies a validated mutation. Values may use explicit `bool:`, `int:`,
`float:`, `string:` or `json:` prefixes. Bare integers, booleans and JSON
containers are recognized; other bare text is a string. Without
`--wait-durable`, the reply may report `durable: false`.

Examples:
  theosctl set config.panel.height 48
  theosctl set config.panel.position string:top
  theosctl set config.panel.modes 'json:[\"left\",\"right\"]'"
        }
        Some("reset") => {
            "\
Usage: theosctl reset <path> [--expected-revision N] [--wait-durable] [--json]

Removes the runtime override for one path. The reported value comes from the
lower layer, and a removed custom key is listed in the change signal."
        }
        Some("schema") => {
            "\
Usage: theosctl schema show <namespace> [--json]

Reads the active schema of one namespace. Validation happens in the daemon when
a mutation is applied; the CLI does not duplicate schema rules."
        }
        Some("config") => {
            "\
Usage: theosctl config reload [--json]
       theosctl config flush [--json]

`reload` rereads the user file and shipped schemas in one transaction.
`flush` requests immediate persistence and reports the durable revision."
        }
        Some("status") => {
            "\
Usage: theosctl status [--json]

Shows the daemon instance ID, current revision, protocol version and
persistence state from the `meta` namespace."
        }
        Some("watch") => {
            "\
Usage: theosctl watch [namespace] [--json]

Prints live `ConfigChanged` events. An optional namespace adds an exact `arg0`
match rule. There is no polling and no retained history; events missed while
the process is stopped must be recovered with `theosctl get`."
        }
        Some("help") => "Usage: theosctl help [command]",
        Some("version") => "Usage: theosctl version",
        Some(_) => USAGE,
    }
}

fn value_to_json(value: &Value) -> Result<JsonValue, ClientError> {
    match value {
        Value::Bool(value) => Ok(JsonValue::Bool(*value)),
        Value::Integer(value) => Ok(JsonValue::from(*value)),
        Value::Float(value) if value.is_finite() => JsonNumber::from_f64(*value)
            .map(JsonValue::Number)
            .ok_or_else(|| ClientError::new("SERVICE_UNAVAILABLE", "non-finite float")),
        Value::Float(_) => Err(ClientError::new(
            "SERVICE_UNAVAILABLE",
            "non-finite float is not a configuration value",
        )),
        Value::String(value) => Ok(JsonValue::String(value.clone())),
        Value::Array(values) => values
            .iter()
            .map(value_to_json)
            .collect::<Result<Vec<_>, _>>()
            .map(JsonValue::Array),
        Value::Object(fields) => {
            let mut result = JsonMap::new();
            for (key, value) in fields {
                result.insert(key.clone(), value_to_json(value)?);
            }
            Ok(JsonValue::Object(result))
        }
    }
}

fn wire_map_to_json(map: &WireMap) -> Result<JsonValue, ClientError> {
    let mut result = JsonMap::new();
    for (key, variant) in map {
        let value = value_from_variant(variant)?;
        result.insert(key.clone(), value_to_json(&value)?);
    }
    Ok(JsonValue::Object(result))
}

fn meta_value(snapshot: &Snapshot, key: &str) -> Option<JsonValue> {
    let variant = snapshot.data.get(key)?;
    let value = value_from_variant(variant).ok()?;
    value_to_json(&value).ok()
}

fn change_to_json(change: &ConfigChange) -> Result<JsonValue, ClientError> {
    Ok(json!({
        "event": "ConfigChanged",
        "namespace": change.namespace,
        "instance_id": change.instance_id,
        "from_revision": change.from_revision,
        "to_revision": change.to_revision,
        "origin": change.origin,
        "changes": wire_map_to_json(&change.changes)?,
        "removed": change.removed,
    }))
}

fn format_change(change: &ConfigChange) -> Result<String, ClientError> {
    let changes = wire_map_to_json(&change.changes)?;
    let removed = JsonValue::Array(
        change
            .removed
            .iter()
            .map(|path| JsonValue::String(path.clone()))
            .collect(),
    );
    Ok(format!(
        "{} {}→{} {} changes={} removed={}",
        change.namespace, change.from_revision, change.to_revision, change.origin, changes, removed
    ))
}

fn print_usage_error(error: &CliError, json: bool) {
    if json {
        eprintln!(
            "{}",
            json!({ "error": { "code": "USAGE", "message": error.to_string() } })
        );
    } else {
        eprintln!("theosctl: {error}");
        eprintln!("try 'theosctl --help'");
    }
}

fn print_runtime_error(error: &ClientError, json: bool) {
    if json {
        eprintln!(
            "{}",
            json!({ "error": { "code": error.code(), "message": error.message() } })
        );
    } else {
        eprintln!("theosctl: {}: {}", error.code(), error.message());
    }
}

/// Runs a parsed command against the public service API.
pub async fn execute(args: Args) -> Result<(), ClientError> {
    let client = SessionClient::connect().await?;
    match args.command {
        Command::Get { path, all, fields } => {
            if all || fields.is_some() {
                // One snapshot round trip covers both selectors, keeping the
                // added daemon work to a single GetSnapshot call.
                let snapshot = client.snapshot(std::slice::from_ref(&path)).await?;
                let revision = snapshot
                    .namespace_revisions
                    .get(&path)
                    .copied()
                    .unwrap_or(snapshot.revision);
                let selected: WireMap = match &fields {
                    Some(names) => {
                        let mut map = WireMap::new();
                        for name in names {
                            let variant = snapshot.data.get(name).ok_or_else(|| {
                                ClientError::new("UNKNOWN_KEY", format!("unknown key {name}"))
                            })?;
                            map.insert(name.clone(), variant.clone());
                        }
                        map
                    }
                    None => snapshot.data.clone(),
                };
                if args.json {
                    let values = wire_map_to_json(&selected)?;
                    println!(
                        "{}",
                        json!({
                            "command": "get",
                            "namespace": path,
                            "revision": revision,
                            "values": values,
                        })
                    );
                } else {
                    for (name, variant) in &selected {
                        let value = value_from_variant(variant)?;
                        println!("{name}={}", value_to_json(&value)?);
                    }
                }
            } else {
                let key = client.get(&path).await?;
                let value = value_to_json(&key.value)?;
                if args.json {
                    println!(
                        "{}",
                        json!({
                            "command": "get",
                            "path": path,
                            "revision": key.revision,
                            "value": value,
                        })
                    );
                } else {
                    println!("{value}");
                }
            }
        }
        Command::Set {
            path,
            value,
            expected_revision,
            wait_durable,
        } => {
            let options = mutation_options(expected_revision, wait_durable)?;
            let outcome = client.set(&path, &value, &options).await?;
            print_mutation("set", outcome, args.json);
        }
        Command::Reset {
            path,
            expected_revision,
            wait_durable,
        } => {
            let options = mutation_options(expected_revision, wait_durable)?;
            let outcome = client.reset(&path, &options).await?;
            print_mutation("reset", outcome, args.json);
        }
        Command::SchemaShow { namespace } => {
            let schema = wire_map_to_json(&client.get_schema(&namespace).await?)?;
            if args.json {
                println!(
                    "{}",
                    json!({
                        "command": "schema_show",
                        "namespace": namespace,
                        "schema": schema,
                    })
                );
            } else {
                println!("{schema:#}");
            }
        }
        Command::ConfigReload => {
            client.reload().await?;
            if args.json {
                println!("{}", json!({ "command": "config_reload" }));
            } else {
                println!("reloaded");
            }
        }
        Command::ConfigFlush => {
            let revision = client.flush().await?;
            if args.json {
                println!(
                    "{}",
                    json!({ "command": "config_flush", "durable_revision": revision })
                );
            } else {
                println!("durable_revision={revision}");
            }
        }
        Command::Status => {
            let snapshot = client.snapshot(&["meta".to_string()]).await?;
            let protocol_version = meta_value(&snapshot, "meta.protocol_version");
            let persistence = meta_value(&snapshot, "meta.persistence");
            if args.json {
                println!(
                    "{}",
                    json!({
                        "command": "status",
                        "instance_id": snapshot.instance_id,
                        "revision": snapshot.revision,
                        "protocol_version": protocol_version,
                        "persistence": persistence,
                    })
                );
            } else {
                println!("instance_id={}", snapshot.instance_id);
                println!("revision={}", snapshot.revision);
                println!(
                    "protocol_version={}",
                    protocol_version
                        .as_ref()
                        .and_then(JsonValue::as_str)
                        .unwrap_or("unknown")
                );
                if let Some(persistence) = persistence {
                    println!("persistence={persistence:#}");
                }
            }
        }
        Command::Watch { namespace } => {
            let mut stream: MessageStream =
                client.watch_config_changed(namespace.as_deref()).await?;
            // The match rule is installed before readiness is reported. This
            // lets callers synchronize without depending on a sleep.
            eprintln!(
                "theosctl: watching {}",
                namespace.as_deref().unwrap_or("all namespaces")
            );
            while let Some(message) = stream.next().await {
                let message = message?;
                let change = ConfigChange::from_message(&message)?;
                if args.json {
                    println!("{}", change_to_json(&change)?);
                } else {
                    println!("{}", format_change(&change)?);
                }
            }
        }
        Command::Help(_) | Command::Version => {}
    }
    Ok(())
}

fn print_mutation(command: &str, outcome: crate::dbus::MutationOutcome, json: bool) {
    if json {
        println!(
            "{}",
            json!({
                "command": command,
                "revision": outcome.revision,
                "durable": outcome.durable,
            })
        );
    } else {
        println!("revision={} durable={}", outcome.revision, outcome.durable);
    }
}

/// Entry point used by the `theosctl` binary.
pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let json_flag = args
        .iter()
        .take_while(|argument| argument.as_str() != "--")
        .any(|argument| argument == "--json");

    let args = match parse(args) {
        Ok(args) => args,
        Err(error) => {
            print_usage_error(&error, json_flag);
            return ExitCode::from(2);
        }
    };

    match args.command {
        Command::Help(topic) => {
            println!("{}", help_text(topic.as_deref()));
            ExitCode::SUCCESS
        }
        Command::Version => {
            if args.json {
                println!(
                    "{}",
                    json!({ "command": "version", "version": env!("CARGO_PKG_VERSION") })
                );
            } else {
                println!("theosctl {}", env!("CARGO_PKG_VERSION"));
            }
            ExitCode::SUCCESS
        }
        command => match zbus::block_on(execute(Args {
            json: args.json,
            command,
        })) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                print_runtime_error(&error, args.json);
                ExitCode::FAILURE
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_str(args: &[&str]) -> Result<Args, CliError> {
        parse(args.iter().copied())
    }

    #[test]
    fn parses_read_commands() {
        let args = parse_str(&["get", "config.panel.height"]).expect("get parses");
        assert!(!args.json);
        assert_eq!(
            args.command,
            Command::Get {
                path: "config.panel.height".to_string(),
                all: false,
                fields: None,
            }
        );
    }

    #[test]
    fn parses_get_all_and_fields() {
        let all = parse_str(&["get", "config.ui", "--all"]).expect("get --all parses");
        assert_eq!(
            all.command,
            Command::Get {
                path: "config.ui".to_string(),
                all: true,
                fields: None,
            }
        );

        let fields = parse_str(&["get", "config.ui", "--fields", "panel,height"])
            .expect("get --fields parses");
        assert_eq!(
            fields.command,
            Command::Get {
                path: "config.ui".to_string(),
                all: false,
                fields: Some(vec![
                    "config.ui.panel".to_string(),
                    "config.ui.height".to_string(),
                ]),
            }
        );
    }

    #[test]
    fn get_all_and_fields_are_mutually_exclusive() {
        let error = parse_str(&["get", "config.ui", "--all", "--fields", "panel"])
            .expect_err("mutually exclusive selectors are rejected");
        assert!(matches!(error, CliError::InvalidValue(_)));
    }

    #[test]
    fn parses_mutation_options_and_values() {
        let args = parse_str(&[
            "set",
            "config.panel.height",
            "48",
            "--expected-revision=12",
            "--wait-durable",
            "--json",
        ])
        .expect("set parses");
        assert!(args.json);
        assert_eq!(
            args.command,
            Command::Set {
                path: "config.panel.height".to_string(),
                value: Value::Integer(48),
                expected_revision: Some(12),
                wait_durable: true,
            }
        );

        let reset = parse_str(&["reset", "config.panel.extra", "--expected-revision", "7"])
            .expect("reset parses");
        assert_eq!(
            reset.command,
            Command::Reset {
                path: "config.panel.extra".to_string(),
                expected_revision: Some(7),
                wait_durable: false,
            }
        );
    }

    #[test]
    fn parses_command_hierarchy_and_global_flags() {
        assert_eq!(
            parse_str(&["schema", "show", "config.panel"])
                .expect("schema parses")
                .command,
            Command::SchemaShow {
                namespace: "config.panel".to_string()
            }
        );
        assert_eq!(
            parse_str(&["config", "reload"])
                .expect("reload parses")
                .command,
            Command::ConfigReload
        );
        assert_eq!(
            parse_str(&["config", "flush"])
                .expect("flush parses")
                .command,
            Command::ConfigFlush
        );
        assert_eq!(
            parse_str(&["watch", "config.panel", "--json"])
                .expect("watch parses")
                .command,
            Command::Watch {
                namespace: Some("config.panel".to_string())
            }
        );
        assert_eq!(
            parse_str(&["--json", "status"])
                .expect("status parses")
                .command,
            Command::Status
        );
    }

    #[test]
    fn help_and_version_are_available_in_both_forms() {
        assert_eq!(
            parse_str(&["--help"]).expect("help parses").command,
            Command::Help(None)
        );
        assert_eq!(
            parse_str(&["help", "set"]).expect("topic parses").command,
            Command::Help(Some("set".to_string()))
        );
        assert_eq!(
            parse_str(&["get", "--help"]).expect("topic parses").command,
            Command::Help(Some("get".to_string()))
        );
        assert_eq!(
            parse_str(&["--version"]).expect("version parses").command,
            Command::Version
        );
        assert!(help_text(Some("set")).contains("--wait-durable"));
    }

    #[test]
    fn literal_tokens_allow_option_like_values() {
        let args = parse_str(&["set", "config.panel.label", "--", "--json"])
            .expect("literal value parses");
        assert!(!args.json);
        assert_eq!(
            args.command,
            Command::Set {
                path: "config.panel.label".to_string(),
                value: Value::String("--json".to_string()),
                expected_revision: None,
                wait_durable: false,
            }
        );
    }

    #[test]
    fn rejects_usage_errors() {
        assert_eq!(parse_str(&[]).unwrap_err(), CliError::MissingCommand);
        assert_eq!(
            parse_str(&["bogus"]).unwrap_err(),
            CliError::UnknownCommand("bogus".to_string())
        );
        assert_eq!(
            parse_str(&["get"]).unwrap_err(),
            CliError::ArgumentCount {
                command: "get",
                expected: 1,
                found: 0,
            }
        );
        assert_eq!(
            parse_str(&["get", "config.panel", "--bogus"]).unwrap_err(),
            CliError::UnknownOption("--bogus".to_string())
        );
        assert_eq!(
            parse_str(&["set", "config.panel.height", "48", "--expected-revision"]).unwrap_err(),
            CliError::MissingOptionValue("--expected-revision".to_string())
        );
        assert!(matches!(
            parse_str(&["set", "config.panel.height", "48", "--expected-revision=x"]).unwrap_err(),
            CliError::InvalidNumber { .. }
        ));
        assert!(parse_str(&["schema", "validate"]).is_err());
    }

    #[test]
    fn parses_explicit_and_inferred_value_types() {
        assert_eq!(parse_value("true"), Ok(Value::Bool(true)));
        assert_eq!(parse_value("int:42"), Ok(Value::Integer(42)));
        assert_eq!(parse_value("float:1.5"), Ok(Value::Float(1.5)));
        assert_eq!(
            parse_value("string:1.5"),
            Ok(Value::String("1.5".to_string()))
        );
        assert_eq!(
            parse_value("json:[1,2]"),
            Ok(Value::Array(vec![Value::Integer(1), Value::Integer(2)]))
        );
        assert_eq!(parse_value("top"), Ok(Value::String("top".to_string())));
        assert!(parse_value("json:null").is_err());
    }

    #[test]
    fn converts_values_and_wire_maps_to_json() {
        let value = Value::Object(BTreeMap::from([("height".to_string(), Value::Integer(48))]));
        let json = value_to_json(&value).expect("value converts");
        assert_eq!(json, json!({ "height": 48 }));

        let options = mutation_options(Some(3), true).expect("options build");
        let options_json = wire_map_to_json(&options).expect("options convert");
        assert_eq!(
            options_json,
            json!({ "expected_revision": 3, "wait_durable": true })
        );
    }
}
