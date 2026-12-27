//! `--llms`: the commands as an agent reads them, in few words, and the
//! arguments of one command as a JSON Schema.
//!
//! Both are read from the tree that also parses the command line and prints
//! the help, so there is no second list to keep. What clap does not tell
//! from outside, such as `required_unless_present`, shows in the usage line
//! (`x-usage`) and in the error of a run that misses it.

use std::any::TypeId;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Arg, ArgAction, Command};
use serde_json::{Map, Value, json};

use crate::Notes;
use crate::contract::{self, Modes};

/// Prints what `path`, such as `fabric job move`, holds: the commands of a
/// group, or the arguments of a command.
pub(crate) fn print(path: &str, modes: Modes) -> ExitCode {
    let mut root = contract::command();
    root.build();
    let words = path.split_whitespace().skip(1);
    let found = words
        .clone()
        .try_fold(&root, |at, word| at.find_subcommand(word));
    let done = found.map_or(Ok(()), |cmd| {
        if cmd.has_subcommands() {
            list(cmd, path, modes)
        } else {
            contract::print_document(modes, &schema(cmd, path))
        }
    });
    if done.is_ok() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

fn list(group: &Command, path: &str, modes: Modes) -> Result<()> {
    let mut commands = Vec::new();
    leaves(group, path, &mut commands);
    if modes.json {
        let commands: Vec<_> = commands
            .iter()
            .map(|(name, cmd)| json!({ "command": name, "summary": about(cmd) }))
            .collect();
        return contract::print_document(modes, &json!({ "commands": commands }));
    }
    let lines: Vec<_> = commands
        .iter()
        .map(|(name, cmd)| format!("{name}: {}", about(cmd)))
        .collect();
    Notes::Stdout.print(&lines)?;
    Notes::Stderr.print(&[
        "For the arguments of a command as a JSON Schema, add --llms to it: fabric run --llms",
    ])
}

fn leaves<'a>(cmd: &'a Command, path: &str, out: &mut Vec<(String, &'a Command)>) {
    for sub in cmd.get_subcommands().filter(|sub| !sub.is_hide_set()) {
        // The built tree gives every group a `help` of its own.
        if sub.get_name() == "help" && path != "fabric" {
            continue;
        }
        let path = format!("{path} {}", sub.get_name());
        if sub.has_subcommands() {
            leaves(sub, &path, out);
        } else {
            out.push((path, sub));
        }
    }
}

fn about(cmd: &Command) -> String {
    cmd.get_about().map(ToString::to_string).unwrap_or_default()
}

/// The JSON Schema of the arguments of `cmd`. `x-cli` is how each is
/// written on the command line; the global options are left out, as the
/// help of a command leaves them out.
fn schema(cmd: &Command, path: &str) -> Value {
    let args: Vec<&Arg> = cmd
        .get_arguments()
        .filter(|arg| !arg.is_hide_set() && !contract::is_global(arg))
        .collect();
    let mut properties = Map::new();
    for arg in &args {
        let mut property = property(arg);
        // clap names a conflict on the side that declares it; it holds on both.
        let conflicts: Vec<_> = args
            .iter()
            .filter(|other| {
                cmd.get_arg_conflicts_with(arg).contains(other)
                    || cmd.get_arg_conflicts_with(other).contains(arg)
            })
            .map(|other| name(other))
            .collect();
        if !conflicts.is_empty() {
            property["x-conflicts-with"] = json!(conflicts);
        }
        properties.insert(name(arg), property);
    }
    let required: Vec<_> = args
        .iter()
        .filter(|arg| arg.is_required_set())
        .map(|arg| name(arg))
        .collect();
    let mut doc = json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": path,
        "description": about(cmd),
        "type": "object",
        "properties": properties,
        "required": required,
        "x-usage": cmd.clone().render_usage().to_string().trim_start_matches("Usage: "),
    });
    let one_of: Vec<Value> = cmd
        .get_groups()
        .filter(|group| group.is_required_set())
        .map(|group| {
            group
                .get_args()
                .filter_map(|id| args.iter().find(|arg| arg.get_id() == id))
                .map(|arg| json!({ "required": [name(arg)] }))
                .collect()
        })
        .collect();
    match one_of.as_slice() {
        [] => {}
        [one] => doc["anyOf"] = one.clone(),
        many => {
            doc["allOf"] = many.iter().map(|one| json!({ "anyOf": one })).collect();
        }
    }
    let examples = contract::examples(path);
    if !examples.is_empty() {
        doc["x-examples"] = json!(examples);
    }
    doc
}

/// An option by its long name, a positional argument by its own.
fn name(arg: &Arg) -> String {
    arg.get_long()
        .map_or_else(|| arg.get_id().to_string(), str::to_owned)
}

fn property(arg: &Arg) -> Value {
    let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
    let long = arg.get_long().map(|long| format!("--{long}"));
    if !arg.get_action().takes_values() {
        return json!({ "type": "boolean", "description": help, "x-cli": long });
    }
    let optional = arg.get_num_args().is_some_and(|n| n.min_values() == 0) && long.is_some();
    let values: Vec<_> = arg
        .get_value_names()
        .unwrap_or_default()
        .iter()
        .map(|value| {
            if optional {
                format!("[<{value}>]")
            } else {
                format!("<{value}>")
            }
        })
        .collect();
    let written = long.into_iter().chain(values).collect::<Vec<_>>().join(" ");
    let mut one = json!({ "type": kind(arg) });
    let choices: Vec<_> = arg
        .get_possible_values()
        .iter()
        .filter(|value| !value.is_hide_set())
        .map(|value| value.get_name().to_owned())
        .collect();
    if !choices.is_empty() {
        one["enum"] = json!(choices);
    }
    let many = matches!(arg.get_action(), ArgAction::Append)
        || arg.get_num_args().is_some_and(|n| n.max_values() > 1);
    let mut property = if many {
        json!({ "type": "array", "items": one })
    } else {
        one
    };
    let defaults: Vec<_> = arg
        .get_default_values()
        .iter()
        .flat_map(|value| {
            let text = value.to_string_lossy().into_owned();
            match arg.get_value_delimiter() {
                Some(between) => text.split(between).map(str::to_owned).collect(),
                None => vec![text],
            }
        })
        .map(|value| typed(kind(arg), &value))
        .collect();
    match defaults.as_slice() {
        [] => {}
        [one] if !many => property["default"] = one.clone(),
        all => property["default"] = json!(all),
    }
    property["description"] = help.into();
    property["x-cli"] = written.into();
    property
}

fn kind(arg: &Arg) -> &'static str {
    let id = arg.get_value_parser().type_id();
    let is = |types: &[TypeId]| types.iter().any(|t| id == *t);
    if is(&[
        TypeId::of::<u8>(),
        TypeId::of::<u16>(),
        TypeId::of::<u32>(),
        TypeId::of::<u64>(),
        TypeId::of::<usize>(),
        TypeId::of::<i32>(),
        TypeId::of::<i64>(),
        TypeId::of::<std::num::NonZeroU32>(),
        TypeId::of::<std::num::NonZeroU64>(),
        TypeId::of::<std::num::NonZeroUsize>(),
    ]) {
        "integer"
    } else if is(&[TypeId::of::<f32>(), TypeId::of::<f64>()]) {
        "number"
    } else if is(&[TypeId::of::<bool>()]) {
        "boolean"
    } else {
        "string"
    }
}

fn typed(kind: &str, value: &str) -> Value {
    if kind == "string" {
        return value.into();
    }
    serde_json::from_str(value).unwrap_or_else(|_| value.into())
}
