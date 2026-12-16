// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Bounded local filesystem operations. Listing uses native Windows en-US ICU
//! collation with .NET IgnoreCase width/kana tailoring. No operation changes the
//! host process's current directory.

use crate::model::*;
use std::collections::BTreeMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

mod shell;
mod spill;

pub fn spec(name: &str) -> Option<CommandSpec> {
    use ParameterKind::{Switch as S, Value as V};
    let (parameters, max_positionals): (&'static [(&'static str, ParameterKind)], usize) =
        match name {
            "get-childitem" => (
                &[
                    ("path", V),
                    ("literalpath", V),
                    ("erroraction", V),
                    ("name", S),
                    ("force", S),
                    ("file", S),
                    ("directory", S),
                    ("hidden", S),
                    ("recurse", S),
                    ("filter", V),
                    ("depth", V),
                    ("include", V),
                    ("exclude", V),
                ],
                1,
            ),
            "get-item" => (&[("path", V), ("literalpath", V), ("force", S)], 1),
            "test-path" => (&[("path", V), ("literalpath", V), ("pathtype", V)], 1),
            "join-path" => (&[("path", V), ("childpath", V)], 2),
            "split-path" => (
                &[("path", V), ("literalpath", V), ("parent", S), ("leaf", S)],
                1,
            ),
            "resolve-path" => (&[("path", V), ("literalpath", V), ("relative", S)], 1),
            "get-location" => (&[], 0),
            "set-location" => (&[("path", V), ("literalpath", V)], 1),
            "new-item" => (
                &[("path", V), ("itemtype", V), ("value", V), ("force", S)],
                1,
            ),
            "copy-item" | "move-item" => (
                &[
                    ("path", V),
                    ("literalpath", V),
                    ("destination", V),
                    ("force", S),
                ],
                2,
            ),
            "rename-item" => (&[("path", V), ("literalpath", V), ("newname", V)], 2),
            "remove-item" => (
                &[
                    ("path", V),
                    ("literalpath", V),
                    ("force", S),
                    ("recurse", S),
                ],
                1,
            ),
            _ => return None,
        };
    Some(CommandSpec {
        parameters,
        max_positionals,
    })
}

fn static_arguments(
    command: &Command,
    context: &Context,
    listing_budget: &mut ListingBudget,
) -> Result<BoundArgs, Unsupported> {
    let metadata =
        spec(&command.name).ok_or_else(|| Unsupported::new("unknown filesystem command"))?;
    if read_command(&command.name) || command.name == "set-location" {
        for argument in &command.arguments {
            if let Argument::Positional(expr) | Argument::Named(_, Some(expr)) = argument {
                reserve_listing_argument(expr, 0, context, listing_budget)
                    .map_err(|error| Unsupported::new(error.message))?;
            }
        }
    }
    let mut args = BoundArgs::default();
    let mut iter = command.arguments.iter();
    while let Some(argument) = iter.next() {
        match argument {
            Argument::Positional(expr) => args.positional.push(static_value(expr)?),
            Argument::Named(name, value) => {
                let name = name.to_ascii_lowercase();
                let kind = metadata
                    .parameters
                    .iter()
                    .find(|(parameter, _)| *parameter == name)
                    .map(|(_, kind)| *kind)
                    .ok_or_else(|| Unsupported::new("unknown filesystem parameter"))?;
                let value = match (kind, value) {
                    (_, Some(expr)) => static_value(expr)?,
                    (ParameterKind::Switch, None) => Value::Bool(true),
                    (ParameterKind::Value, None) => match iter.next() {
                        Some(Argument::Positional(expr)) => static_value(expr)?,
                        _ => return Err(Unsupported::new("missing filesystem parameter value")),
                    },
                };
                args.named.insert(name, value);
            }
        }
    }
    normalize_arguments(command, &mut args);
    validate_args(&command.name, &args).map_err(|error| Unsupported::new(error.message))?;
    Ok(args)
}

pub(crate) fn normalize_arguments(command: &Command, args: &mut BoundArgs) {
    if crate::intrinsics::canonical(&command.name) == "get-childitem" && args.get("depth").is_some()
    {
        let recurse = args.get("recurse").cloned().unwrap_or(Value::Bool(true));
        for argument in &command.arguments {
            if let Argument::Named(name, _) = argument {
                if name.eq_ignore_ascii_case("depth") {
                    args.named.insert("recurse".into(), Value::Bool(true));
                } else if name.eq_ignore_ascii_case("recurse") {
                    args.named.insert("recurse".into(), recurse.clone());
                }
            }
        }
    }
}
/// Static eligibility check used by whole-invocation preflight. Runtime checks
/// remain necessary because another statement/process can change a directory.
pub fn validate(command: &Command, context: &Context) -> Result<(), Unsupported> {
    let mut listing_budget = ListingBudget::new(context);
    let args = static_arguments(command, context, &mut listing_budget)?;
    if command.name == "set-location" {
        let text = location_argument(&args).map_err(|error| Unsupported::new(error.message))?;
        reserve_location_path(&text, context, &mut listing_budget)
            .map_err(|error| Unsupported::new(error.message))?;
        if args.get("literalpath").is_none() && has_provider_wildcards(&text) {
            resolve_location(&args, context, &mut listing_budget)
                .map_err(|error| Unsupported::new(error.message))?;
        } else {
            read_source("set-location", &text, &args, context, &mut listing_budget)
                .map_err(|error| Unsupported::new(error.message))?;
        }
        return Ok(());
    }
    if read_command(&command.name) {
        let (_, output) = read_query(&command.name, &args, &[], context, &mut listing_budget)
            .map_err(|error| Unsupported::new(error.message))?;
        let wildcard = args.get("literalpath").is_none()
            && path_values(&args, &[], command.name == "get-childitem")
                .map_err(|error| Unsupported::new(error.message))?
                .iter()
                .any(|path| has_provider_wildcards(path));
        let multiple = path_values(&args, &[], command.name == "get-childitem")
            .map_err(|error| Unsupported::new(error.message))?
            .len()
            > 1;
        if !output.errors.is_empty() && (command.name == "get-childitem" || wildcard || multiple) {
            return Err(Unsupported::new(
                "cannot inspect filesystem enumeration metadata",
            ));
        }
        return Ok(());
    }
    for path in path_values(&args, &[], command.name == "get-location")
        .map_err(|error| Unsupported::new(error.message))?
    {
        local_path(&path, context).map_err(|error| Unsupported::new(error.message))?;
    }
    for key in ["destination", "childpath", "newname"] {
        if let Some(value) = args.get(key) {
            let value = scalar_string(value).map_err(|error| Unsupported::new(error.message))?;
            validate_path_text(&value).map_err(|error| Unsupported::new(error.message))?;
        }
    }
    // Positional destination/child arguments need the same provider guard.
    if let Some(value) = args.positional.get(1) {
        validate_path_text(&scalar_string(value).map_err(|error| Unsupported::new(error.message))?)
            .map_err(|error| Unsupported::new(error.message))?;
    }
    Ok(())
}

/// Called only when filesystem objects reach an ordinary display sink.
/// Projections and nonrecursive -Name do not require link-target display.
pub fn validate_display(command: &Command, context: &Context) -> Result<(), Unsupported> {
    if !cfg!(windows) {
        return Err(Unsupported::new(
            "native filesystem display is currently Windows-only",
        ));
    }
    let mut budget = ListingBudget::new(context);
    let args = static_arguments(command, context, &mut budget)?;
    if command.name == "get-childitem" && args.flag("name") {
        return Ok(());
    }
    if read_command(&command.name) {
        let (entries, _) = read_query(&command.name, &args, &[], context, &mut budget)
            .map_err(|error| Unsupported::new(error.message))?;
        for entry in entries {
            validate_display_metadata(&entry.metadata)?;
        }
        return Ok(());
    }
    for path in path_values(&args, &[], false).map_err(|error| Unsupported::new(error.message))? {
        context
            .check_cancelled()
            .map_err(|error| Unsupported::new(error.message))?;
        let path = local_path(&path, context).map_err(|error| Unsupported::new(error.message))?;
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            // Missing sources emit errors, while New-Item can create a regular
            // file/directory. Neither introduces an unknown link display.
            continue;
        };
        if selected(&metadata, &args, &path) {
            validate_display_metadata(&metadata)?;
        }
    }
    Ok(())
}

/// Wildcard root resolution and manual Include/Exclude recursion still use
/// bounded collection. A simple source can yield to display or safe transforms.
pub(crate) fn stream_source_eligible(args: &BoundArgs) -> bool {
    if crate::intrinsics::environment::handles(args)
        || args.get("include").is_some()
        || args.get("exclude").is_some()
    {
        return false;
    }
    let source = args
        .get("literalpath")
        .or_else(|| args.get("path"))
        .or_else(|| args.positional.first());
    match source {
        None => true,
        Some(Value::String(path)) => {
            args.get("literalpath").is_some() || !has_provider_wildcards(path)
        }
        _ => false,
    }
}

pub(crate) fn validate_stream_display(
    command: &Command,
    context: &Context,
) -> Result<bool, Unsupported> {
    Ok(validate_stream_source(command, context, true)?.is_some())
}

/// Validate without retaining the tree. The returned proof concerns all names,
/// not just the first directory or the values a downstream filter might keep.
pub(crate) fn validate_stream_source(
    command: &Command,
    context: &Context,
    display: bool,
) -> Result<Option<bool>, Unsupported> {
    let mut budget = ListingBudget::new(context);
    let args = static_arguments(command, context, &mut budget)?;
    if !stream_source_eligible(&args) {
        return Ok(None);
    }
    if !cfg!(windows) {
        return Err(Unsupported::new(
            "native filesystem display is currently Windows-only",
        ));
    }
    let names = args.flag("name");
    let mut source = ChildItemSource::with_budget(args, context, budget)
        .map_err(|error| Unsupported::new(error.message))?;
    let mut ascii = true;
    while let Some(event) = source
        .next_entry(context)
        .map_err(|error| Unsupported::new(error.message))?
    {
        match event {
            EntryEvent::Entry(entry) => {
                ascii &= name_is_printable_ascii(&entry.name);
                if display && !names {
                    validate_display_metadata(&entry.metadata)?;
                }
            }
            EntryEvent::Snapshot(entry, name) => {
                ascii &= name_is_printable_ascii(&name);
                if display && !names {
                    entry.validate_display()?;
                }
            }
            EntryEvent::Error(_) => {
                return Err(Unsupported::new(
                    "cannot inspect filesystem enumeration metadata",
                ))
            }
        }
    }
    Ok(Some(ascii))
}

pub(crate) enum ChildItemEvent {
    Value(Value),
    Error(String),
}

enum EntryEvent {
    Entry(Entry),
    Error(String),
    Snapshot(spill::Row, String),
}

struct DirectoryFrame {
    entries: Vec<Entry>,
    output: usize,
    recurse: Option<usize>,
    depth: usize,
    bytes: usize,
}

/// An owned, synchronous producer. No Context borrow survives a pull, so a
/// callback can run before the next directory is touched.
pub(crate) struct ChildItemSource {
    shell: Option<Box<shell::Traversal>>,
    args: BoundArgs,
    root: PathBuf,
    initial: Option<PathBuf>,
    frames: Vec<DirectoryFrame>,
    collator: Option<ListingCollator>,
    filter: Option<FilterPattern>,
    budget: ListingBudget,
    visited: usize,
    errors: std::vec::IntoIter<String>,
    error_bytes: usize,
    result_bytes: usize,
}

impl ChildItemSource {
    pub(crate) fn error_action_stop(&self) -> bool {
        matches!(self.args.get("erroraction"), Some(Value::String(action)) if action.eq_ignore_ascii_case("Stop"))
    }

    pub(crate) fn new(args: BoundArgs, context: &Context) -> Result<Self, EngineError> {
        Self::with_budget(args, context, ListingBudget::new(context))
    }

    fn with_budget(
        args: BoundArgs,
        context: &Context,
        mut budget: ListingBudget,
    ) -> Result<Self, EngineError> {
        budget.shell_stream = context.shell_filesystem_streaming;
        budget.pattern.shell_stream = context.shell_filesystem_streaming;
        context.check_cancelled()?;
        validate_args("get-childitem", &args)?;
        if !stream_source_eligible(&args) {
            return Err(EngineError::new(
                "filesystem streaming source form is not qualified",
            ));
        }
        let paths = listing_paths(&args, &[], context, &mut budget)?;
        let source = read_source("get-childitem", &paths[0], &args, context, &mut budget)?;
        let shell = if context.shell_filesystem_streaming {
            Some(Box::new(shell::Traversal::new(
                args.clone(),
                source.path.clone(),
                context,
                ListingBudget::new(context),
            )?))
        } else {
            None
        };
        let filter = args
            .get("filter")
            .map(scalar_string)
            .transpose()?
            .map(|pattern| FilterPattern::parse(&pattern, &mut budget))
            .transpose()?;
        Ok(Self {
            shell,
            args,
            root: source.path.clone(),
            initial: Some(source.path),
            frames: Vec::new(),
            collator: Some(listing_profile(context)?),
            filter,
            budget,
            visited: 0,
            errors: Vec::new().into_iter(),
            error_bytes: 0,
            result_bytes: 0,
        })
    }

    fn load_directory(
        &mut self,
        path: &Path,
        depth: usize,
        context: &Context,
    ) -> Result<(), EngineError> {
        // A callback or another process may replace a queued directory after
        // its parent was enumerated. Never follow the replacement as a link.
        match fs::symlink_metadata(path) {
            Ok(metadata) if is_link(&metadata) => {
                return Err(EngineError::new(
                    "enumeration of a reparse-point root requires pwsh",
                ))
            }
            Ok(_) => {}
            Err(error) => {
                let mut output = CommandOutput::default();
                let before = self.budget.retained;
                listing_error(&mut output, path, error, context, &mut self.budget)?;
                self.error_bytes = self.budget.retained - before;
                self.errors = output.errors.into_iter();
                return Ok(());
            }
        }
        let before = self.budget.retained;
        let frame_bytes = std::mem::size_of::<DirectoryFrame>().saturating_mul(2);
        self.budget.reserve(frame_bytes)?;
        let mut query = ReadQuery {
            args: &self.args,
            context,
            budget: &mut self.budget,
            collator: self.collator.take(),
            filter: None,
            include: Vec::new(),
            exclude: Vec::new(),
            visited: self.visited,
            entries: Vec::new(),
            output: CommandOutput::default(),
            resolving: false,
            path_manual: false,
            normalized_pattern: false,
        };
        let (entries, bytes) = query.directory_entries(path, depth)?;
        self.visited = query.visited;
        self.collator = query.collator;
        self.errors = query.output.errors.into_iter();
        self.error_bytes = self.budget.retained - before - bytes - frame_bytes;
        self.frames.push(DirectoryFrame {
            entries,
            bytes: bytes + frame_bytes,
            depth,
            output: 0,
            recurse: None,
        });
        Ok(())
    }

    fn entry(
        &mut self,
        path: &Path,
        metadata: &Metadata,
        context: &Context,
    ) -> Result<EntryEvent, EngineError> {
        context.check_cancelled()?;
        let before = self.budget.retained;
        reserve_listing_result(path, &self.args, &mut self.budget)?;
        let name =
            if recursive(&self.args) && path != self.root {
                path_text(path.strip_prefix(&self.root).map_err(|_| {
                    EngineError::new("filesystem result escaped its enumeration root")
                })?)?
            } else {
                file_name(path)?
            };
        self.budget.reserve(name.len())?;
        self.result_bytes = self.budget.retained - before;
        Ok(EntryEvent::Entry(Entry {
            path: path.into(),
            metadata: metadata.clone(),
            key: Vec::new(),
            name: name.into(),
            order: 0,
        }))
    }

    fn next_entry(&mut self, context: &Context) -> Result<Option<EntryEvent>, EngineError> {
        if let Some(shell) = &mut self.shell {
            return shell.next(context);
        }
        context.check_cancelled()?;
        self.budget.retained -= std::mem::take(&mut self.result_bytes);
        if let Some(path) = self.initial.take() {
            match fs::symlink_metadata(&path) {
                Ok(metadata) if is_directory(&metadata) => {
                    if is_link(&metadata) {
                        return Err(EngineError::new(
                            "enumeration of a reparse-point root requires pwsh",
                        ));
                    }
                    self.load_directory(&path, 0, context)?;
                }
                Ok(metadata) if selected(&metadata, &self.args, &path) => {
                    return self.entry(&path, &metadata, context).map(Some);
                }
                Ok(_) => return Ok(None),
                Err(error) => {
                    let mut output = CommandOutput::default();
                    let before = self.budget.retained;
                    listing_error(&mut output, &path, error, context, &mut self.budget)?;
                    self.error_bytes = self.budget.retained - before;
                    self.errors = output.errors.into_iter();
                }
            }
        }
        loop {
            context.check_cancelled()?;
            if let Some(error) = self.errors.next() {
                return Ok(Some(EntryEvent::Error(error)));
            }
            self.budget.retained -= std::mem::take(&mut self.error_bytes);
            let Some(frame) = self.frames.last_mut() else {
                return Ok(None);
            };
            if frame.output < frame.entries.len() {
                let entry = &frame.entries[frame.output];
                frame.output += 1;
                if selected(&entry.metadata, &self.args, &entry.path)
                    && self
                        .filter
                        .as_ref()
                        .map(|filter| filter.matches(file_name(&entry.path)?))
                        .transpose()?
                        .unwrap_or(true)
                {
                    let path = entry.path.clone();
                    let metadata = entry.metadata.clone();
                    return self.entry(&path, &metadata, context).map(Some);
                }
                continue;
            }
            if descend(&self.args, frame.depth) {
                let cursor = frame.recurse.get_or_insert_with(|| {
                    if !self.args.flag("name") {
                        frame.entries.sort_by_key(|entry| entry.order);
                    }
                    0
                });
                if let Some(entry) = frame.entries.get(*cursor) {
                    *cursor += 1;
                    if is_directory(&entry.metadata) && !is_link(&entry.metadata) {
                        let path = entry.path.clone();
                        let depth = frame.depth + 1;
                        self.load_directory(&path, depth, context)?;
                    }
                    continue;
                }
            }
            let frame = self.frames.pop().expect("active directory frame");
            let bytes = frame.bytes;
            drop(frame);
            self.budget.retained -= bytes;
        }
    }

    pub(crate) fn next(
        &mut self,
        context: &Context,
    ) -> Result<Option<ChildItemEvent>, EngineError> {
        self.next_entry(context)?
            .map(|event| {
                Ok(match event {
                    EntryEvent::Error(message) => ChildItemEvent::Error(message),
                    EntryEvent::Entry(entry) => ChildItemEvent::Value(if self.args.flag("name") {
                        Value::String(entry.name)
                    } else {
                        item_record(&entry.path, &entry.metadata)?
                    }),
                    EntryEvent::Snapshot(entry, name) => {
                        ChildItemEvent::Value(if self.args.flag("name") {
                            Value::String(name)
                        } else {
                            entry.value()?
                        })
                    }
                })
            })
            .transpose()
    }
}

fn validate_display_metadata(metadata: &Metadata) -> Result<(), Unsupported> {
    if is_link(metadata) {
        return Err(Unsupported::new(
            "ordinary filesystem reparse-point display requires link-target support",
        ));
    }
    metadata
        .modified()
        .map(|_| ())
        .map_err(|error| Unsupported::new(format!("filesystem display timestamp: {error}")))
}

/// A separate proof for evaluators whose comparisons require printable ASCII.
/// Unicode listing/display remains eligible when no such comparison is used.
pub fn names_are_ascii(command: &Command, context: &Context) -> Result<bool, Unsupported> {
    let mut budget = ListingBudget::new(context);
    let args = static_arguments(command, context, &mut budget)?;
    if read_command(&command.name) {
        let (entries, _) = read_query(&command.name, &args, &[], context, &mut budget)
            .map_err(|error| Unsupported::new(error.message))?;
        return Ok(entries
            .iter()
            .all(|entry| name_is_printable_ascii(&entry.name)));
    }
    for path in path_values(&args, &[], false).map_err(|error| Unsupported::new(error.message))? {
        context
            .check_cancelled()
            .map_err(|error| Unsupported::new(error.message))?;
        let path = local_path(&path, context).map_err(|error| Unsupported::new(error.message))?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) if command.name == "new-item" => {
                if !name_is_printable_ascii(
                    file_name(&path).map_err(|error| Unsupported::new(error.message))?,
                ) {
                    return Ok(false);
                }
                continue;
            }
            Err(_) => continue,
        };
        if selected(&metadata, &args, &path)
            && !name_is_printable_ascii(
                file_name(&path).map_err(|error| Unsupported::new(error.message))?,
            )
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn name_is_printable_ascii(name: &str) -> bool {
    name.bytes().all(|byte| (0x20..=0x7e).contains(&byte))
}

fn static_value(expr: &Expr) -> Result<Value, Unsupported> {
    match expr {
        Expr::Literal(value) => Ok(value.clone()),
        Expr::Array(values) => values
            .iter()
            .map(static_value)
            .collect::<Result<Vec<_>, _>>()
            .map(Value::Array),
        _ => Err(Unsupported::new(
            "filesystem source arguments must be static for preflight",
        )),
    }
}

pub fn execute(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &mut Context,
) -> Result<CommandOutput, EngineError> {
    context.check_cancelled()?;
    validate_args(name, args)?;
    if name == "get-location" {
        return Ok(CommandOutput {
            values: vec![location_record(&context.cwd)?],
            ..Default::default()
        });
    }
    if name == "join-path" || name == "split-path" {
        return path_command(name, args, input, context);
    }
    let mut listing_budget = ListingBudget::new(context);
    if name == "set-location" {
        let (path, output) = resolve_location(args, context, &mut listing_budget)?;
        context.check_cancelled()?;
        if let Some(path) = path {
            context.cwd = path;
        }
        return Ok(output);
    }
    if read_command(name) {
        let (entries, mut output) = read_query(name, args, input, context, &mut listing_budget)?;
        for entry in entries {
            context.check_cancelled()?;
            let value = if args.flag("name") {
                Value::String(entry.name)
            } else {
                item_record(&entry.path, &entry.metadata)?
            };
            push_value(&mut output, value, context)?;
        }
        return Ok(output);
    }
    let paths = path_values(args, input, false)?;
    // Validate every source before any operation, rather than discovering a
    // provider-qualified second source after mutating the first one.
    let paths = paths
        .iter()
        .map(|path| local_path(path, context))
        .collect::<Result<Vec<_>, _>>()?;
    if paths.len() > context.limits.max_values || paths.len() > context.limits.max_steps {
        return Err(EngineError::new("filesystem path count limit exceeded"));
    }
    let mut output = CommandOutput::default();
    for path in paths {
        context.check_cancelled()?;
        match name {
            "resolve-path" => match fs::symlink_metadata(&path) {
                Ok(_) => {
                    // PowerShell resolves provider paths, not symbolic-link targets.
                    let value = if args.flag("relative") {
                        Value::String(relative_path(&context.cwd, &path)?)
                    } else {
                        location_record(&path)?
                    };
                    push_value(&mut output, value, context)?;
                }
                Err(error) => push_error(&mut output, &path, error, context)?,
            },
            "new-item" => new_item(&path, args, context, &mut output)?,
            "copy-item" | "move-item" | "rename-item" => {
                transfer(name, &path, args, context, &mut output)?
            }
            "remove-item" => {
                if is_protected_removal(&path, &context.cwd) {
                    push_error(
                        &mut output,
                        &path,
                        "refusing to remove the current directory or an ancestor",
                        context,
                    )?;
                    continue;
                }
                let mut entries = Vec::new();
                let mut count = 0;
                collect_removal(
                    &path,
                    args.flag("recurse"),
                    args.flag("force"),
                    0,
                    &mut count,
                    &mut entries,
                    context,
                    &mut output,
                )?;
                // A failed preflight must not turn a nonrecursive removal into
                // an implicit recursive deletion, or delete only part of a tree.
                for (entry, metadata) in entries {
                    context.check_cancelled()?;
                    if args.flag("force") {
                        if let Err(error) = clear_attributes(&entry, &metadata, 1 | 2 | 4) {
                            push_error(&mut output, &entry, error, context)?;
                            continue;
                        }
                    }
                    let result = if is_directory(&metadata) {
                        fs::remove_dir(&entry)
                    } else {
                        fs::remove_file(&entry)
                    };
                    if let Err(error) = result {
                        if args.flag("force") {
                            restore_attributes(&entry, &metadata);
                        }
                        push_error(&mut output, &entry, error, context)?;
                    }
                }
            }
            _ => return Err(EngineError::new("unknown filesystem command")),
        }
    }
    Ok(output)
}

fn validate_args(name: &str, args: &BoundArgs) -> Result<(), EngineError> {
    if let Some(action) = args.get("erroraction") {
        if !matches!(action, Value::String(action) if action.eq_ignore_ascii_case("Stop")) {
            return Err(EngineError::new(
                "filesystem ErrorAction supports only Stop",
            ));
        }
    }
    if name == "new-item" && args.get("value").is_some() {
        return Err(EngineError::new(
            "filesystem New-Item -Value is not implemented",
        ));
    }
    let metadata = spec(name).ok_or_else(|| EngineError::new("unknown filesystem command"))?;
    if args.positional.len() > metadata.max_positionals {
        return Err(EngineError::new("too many filesystem arguments"));
    }
    for (name, value) in &args.named {
        let kind = metadata
            .parameters
            .iter()
            .find(|(parameter, _)| parameter == name)
            .map(|(_, kind)| kind)
            .ok_or_else(|| EngineError::new(format!("unsupported parameter: {name}")))?;
        if matches!(kind, ParameterKind::Switch) && !matches!(value, Value::Bool(_)) {
            return Err(EngineError::new("switch arguments must be Boolean"));
        }
    }
    if args.get("path").is_some() && args.get("literalpath").is_some() {
        return Err(EngineError::new(
            "Path and LiteralPath are mutually exclusive",
        ));
    }
    if (args.get("path").is_some() || args.get("literalpath").is_some())
        && !args.positional.is_empty()
    {
        return Err(EngineError::new(
            "do not mix named Path with positional path arguments",
        ));
    }
    if name == "split-path" && args.flag("parent") && args.flag("leaf") {
        return Err(EngineError::new("Parent and Leaf are mutually exclusive"));
    }
    if let Some(depth) = args.get("depth") {
        if !depth
            .as_integer()
            .is_some_and(|value| (0..=4_294_967_295).contains(&value))
        {
            return Err(EngineError::new("Depth must be a constant UInt32"));
        }
    }
    for (parameter, permitted) in [
        ("pathtype", &["any", "leaf", "container"][..]),
        ("itemtype", &["file", "directory"][..]),
    ] {
        if let Some(value) = args.get(parameter) {
            if !permitted.contains(&scalar_string(value)?.to_ascii_lowercase().as_str()) {
                return Err(EngineError::new(format!(
                    "unsupported {parameter}; expected {}",
                    permitted.join(", ")
                )));
            }
        }
    }
    Ok(())
}

fn scalar_string(value: &Value) -> Result<String, EngineError> {
    match value {
        Value::String(value) => Ok(value.clone()),
        _ => Err(EngineError::new("filesystem paths must be strings")),
    }
}

fn path_values(
    args: &BoundArgs,
    input: &[Value],
    default: bool,
) -> Result<Vec<String>, EngineError> {
    let source = args
        .get("literalpath")
        .or_else(|| args.get("path"))
        .or_else(|| args.positional.first());
    let mut paths = Vec::new();
    fn append(value: &Value, paths: &mut Vec<String>) -> Result<(), EngineError> {
        if let Value::Array(values) = value {
            for value in values {
                paths.push(scalar_string(value)?);
            }
        } else {
            paths.push(scalar_string(value)?);
        }
        Ok(())
    }
    if let Some(value) = source {
        append(value, &mut paths)?;
    } else if !input.is_empty() {
        for value in input {
            append(value, &mut paths)?;
        }
    } else if default {
        paths.push(".".into());
    } else {
        return Err(EngineError::new("missing Path argument"));
    }
    if paths.is_empty() {
        return Err(EngineError::new("Path cannot be an empty array"));
    }
    Ok(paths)
}

fn validate_path_text(value: &str) -> Result<(), EngineError> {
    if value.is_empty() || value.contains('\0') {
        return Err(EngineError::new("path is empty or contains NUL"));
    }
    if value.contains(['*', '?', '[', ']']) {
        return Err(EngineError::new(
            "wildcard paths are outside the native profile",
        ));
    }
    if value.starts_with('~') || value.contains("::") {
        return Err(EngineError::new(
            "home/provider-qualified paths are outside the native profile",
        ));
    }
    let bytes = value.as_bytes();
    let drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/');
    let rest = if drive { &value[2..] } else { value };
    if rest.contains(':') || value.starts_with("\\\\") || value.starts_with("//") {
        return Err(EngineError::new(
            "only literal local filesystem paths are supported",
        ));
    }
    #[cfg(windows)]
    for part in rest.split(['\\', '/']) {
        if part == "." || part == ".." || part.is_empty() {
            continue;
        }
        let base = part
            .split('.')
            .next()
            .unwrap_or("")
            .trim_end_matches(' ')
            .to_ascii_uppercase();
        if part.ends_with(['.', ' '])
            || part.contains(['<', '>', '|', '"'])
            || part.chars().any(|ch| ch.is_control())
            || matches!(
                base.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$" | "CLOCK$"
            )
            || (base.len() == 4
                && (base.starts_with("COM") || base.starts_with("LPT"))
                && base.as_bytes()[3].is_ascii_digit())
            || ((base.starts_with("COM") || base.starts_with("LPT"))
                && matches!(&base[3..], "¹" | "²" | "³"))
        {
            return Err(EngineError::new(
                "ambiguous Win32 or device paths are outside the native profile",
            ));
        }
    }
    Ok(())
}

fn local_path(value: &str, context: &Context) -> Result<PathBuf, EngineError> {
    validate_path_text(value)?;
    normalize_local_path(value, context)
}

fn normalize_local_path(value: &str, context: &Context) -> Result<PathBuf, EngineError> {
    #[cfg(windows)]
    let value = value.replace('/', "\\");
    let path = Path::new(&value);
    let combined = if path.is_absolute() {
        path.to_owned()
    } else {
        context.cwd.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in combined.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    path_text(&normalized)?;
    Ok(normalized)
}

fn path_text(path: &Path) -> Result<&str, EngineError> {
    path.to_str()
        .ok_or_else(|| EngineError::new("path cannot be represented as Unicode"))
}

fn file_name(path: &Path) -> Result<&str, EngineError> {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_str()
        .ok_or_else(|| EngineError::new("filename cannot be represented as Unicode"))
}

fn is_directory(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x10 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.is_dir()
    }
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Conservatively do not traverse any reparse point, including junctions.
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn hidden(metadata: &Metadata, path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let _ = path;
        metadata.file_attributes() & 2 != 0
    }
    #[cfg(not(windows))]
    {
        let _ = metadata;
        path.file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with('.'))
    }
}

fn selected(metadata: &Metadata, args: &BoundArgs, path: &Path) -> bool {
    (!args.flag("file") || !is_directory(metadata))
        && (!args.flag("directory") || is_directory(metadata))
        && (!args.flag("hidden") || hidden(metadata, path))
        && (args.flag("force") || args.flag("hidden") || !hidden(metadata, path))
}

fn item_record(path: &Path, metadata: &Metadata) -> Result<Value, EngineError> {
    let directory = is_directory(metadata);
    let mut fields = BTreeMap::from([
        ("Name".into(), Value::String(file_name(path)?.into())),
        ("FullName".into(), Value::String(path_text(path)?.into())),
        ("PSIsContainer".into(), Value::Bool(directory)),
    ]);
    if !directory {
        let length = i64::try_from(metadata.len())
            .map_err(|_| EngineError::new("file length exceeds native integer range"))?;
        fields.insert("Length".into(), Value::Int(length));
    }
    let object = NativeObject::new(ObjectKind::FileSystem, fields);
    #[cfg(windows)]
    let object = {
        use std::os::windows::fs::MetadataExt;
        object.with_display(ObjectDisplay::FileSystem {
            attributes: metadata.file_attributes(),
            modified: metadata.modified()?,
        })
    };
    Ok(Value::Object(object))
}

fn location_record(path: &Path) -> Result<Value, EngineError> {
    let text = path_text(path)?.to_owned();
    Ok(Value::Object(NativeObject::new(
        ObjectKind::PathInfo,
        BTreeMap::from([
            ("Path".into(), Value::String(text.clone())),
            ("ProviderPath".into(), Value::String(text)),
        ]),
    )))
}

pub(crate) fn current_location(context: &Context) -> Result<Value, EngineError> {
    location_record(&context.cwd)
}

fn location_argument(args: &BoundArgs) -> Result<String, EngineError> {
    let text = scalar_string(
        args.get("literalpath")
            .or_else(|| args.get("path"))
            .or_else(|| args.positional.first())
            .ok_or_else(|| EngineError::new("Set-Location requires an explicit local path"))?,
    )?;
    if text.is_empty()
        || text.chars().any(|ch| ch.is_control())
        || text.contains(['<', '>', '|', '"'])
        || (args.get("literalpath").is_none() && matches!(text.as_str(), "-" | "+"))
    {
        return Err(EngineError::new(
            "home/history or invalid local Set-Location paths require pwsh",
        ));
    }
    Ok(text)
}

fn reserve_location_path(
    text: &str,
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<(), EngineError> {
    context.check_cancelled()?;
    if context.limits.max_values == 0 || context.limits.max_steps == 0 {
        return Err(EngineError::new("location path count limit exceeded"));
    }
    budget.reserve(
        context
            .cwd
            .as_os_str()
            .len()
            .saturating_add(text.len())
            .saturating_add(2)
            .saturating_mul(16),
    )
}

fn location_failure(
    text: &str,
    multiple: bool,
    budget: &mut ListingBudget,
) -> Result<(Option<PathBuf>, CommandOutput), EngineError> {
    budget.reserve(text.len().saturating_mul(2).saturating_add(256))?;
    let message = if multiple {
        format!("Cannot set the location because path '{text}' resolved to multiple containers. You can only set the location to a single container at a time.")
    } else {
        format!("Cannot find path '{text}' because it does not exist.")
    };
    Ok((
        None,
        CommandOutput {
            error_records: vec![NativeErrorRecord::new("Set-Location", message)],
            ..Default::default()
        },
    ))
}

fn resolve_location(
    args: &BoundArgs,
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<(Option<PathBuf>, CommandOutput), EngineError> {
    let text = location_argument(args)?;
    reserve_location_path(&text, context, budget)?;
    let literal = args.get("literalpath").is_some();
    if literal || !has_provider_wildcards(&text) {
        let path = read_source("set-location", &text, args, context, budget)?.path;
        return match fs::metadata(&path) {
            Ok(metadata) if is_directory(&metadata) => Ok((
                Some(canonical_location(&path, budget)?),
                CommandOutput::default(),
            )),
            Ok(_) => location_failure(&text, false, budget),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                let missing = if literal {
                    text.as_str()
                } else {
                    path_text(&path)?
                };
                location_failure(missing, false, budget)
            }
            Err(error) => Err(error.into()),
        };
    }
    // SessionState.SetLocation resolves every path, ignores files, and rejects
    // a second container. It does not choose the first sorted wildcard match.
    let mut chars = text.char_indices();
    let first_glob = loop {
        let (index, ch) = chars
            .next()
            .ok_or_else(|| EngineError::new("missing location wildcard"))?;
        if ch == '`' {
            chars.next();
        } else if matches!(ch, '*' | '?' | '[' | ']') {
            break index;
        }
    };
    let prefix = text[..first_glob]
        .rfind(['\\', '/'])
        .map_or(".", |end| &text[..=end]);
    let prefix = provider_literal_path(prefix, context)?;
    match fs::metadata(&prefix) {
        Ok(metadata) if !is_directory(&metadata) => return location_failure(&text, false, budget),
        Ok(_) => {}
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            return location_failure(path_text(&prefix)?, false, budget);
        }
        Err(error) => return Err(error.into()),
    }
    let (parent, leaf) = text.rfind(['\\', '/']).map_or((".", text.as_str()), |end| {
        (&text[..=end], &text[end + 1..])
    });
    let parent = if has_provider_wildcards(parent) {
        parent.trim_end_matches(['\\', '/'])
    } else {
        parent
    };
    let mut query = ReadQuery {
        args,
        context,
        budget,
        collator: Some(listing_profile(context)?),
        filter: None,
        include: Vec::new(),
        exclude: Vec::new(),
        visited: 0,
        entries: Vec::new(),
        output: CommandOutput::default(),
        resolving: false,
        path_manual: false,
        normalized_pattern: false,
    };
    let parents = query.parents(parent, 0)?;
    if leaf.is_empty() {
        for parent in parents {
            let metadata = fs::symlink_metadata(&parent)?;
            query.retain(&parent, &metadata, file_name(&parent)?.into())?;
        }
    } else {
        let pattern = PathPattern::parse(leaf, args, query.budget)?;
        for parent in parents {
            if is_link(&fs::symlink_metadata(&parent)?) {
                return Err(EngineError::new(
                    "location glob enumeration through a reparse-point root requires pwsh",
                ));
            }
            query.directory(&parent, &parent, Some(&pattern), 0)?;
        }
    }
    if !query.output.errors.is_empty() {
        return Err(EngineError::new("location provider enumeration failed"));
    }
    let mut directory = None;
    for entry in query.entries {
        context.check_cancelled()?;
        if is_directory(&entry.metadata) {
            // Metadata follows only this named target, never a recursive walk.
            if !fs::metadata(&entry.path)?.is_dir() {
                continue;
            }
            if directory.is_some() {
                return location_failure(&text, true, query.budget);
            }
            directory = Some(entry.path);
        }
    }
    match directory {
        Some(path) => Ok((
            Some(canonical_location(&path, query.budget)?),
            CommandOutput::default(),
        )),
        None => location_failure(&text, false, query.budget),
    }
}

pub(crate) fn initial_location(context: &Context) -> Result<PathBuf, EngineError> {
    #[cfg(windows)]
    {
        let path = normalize_local_path(".", context)?;
        let text = path_text(&path)?;
        let text = text.strip_prefix("\\\\?\\").unwrap_or(text);
        let bytes = text.as_bytes();
        if bytes.len() < 3
            || !bytes[0].is_ascii_alphabetic()
            || bytes[1] != b':'
            || bytes[2] != b'\\'
            || text.contains('\0')
            || text.encode_utf16().count() >= 32_768
        {
            return Err(EngineError::new(
                "initial location is outside the native local-drive path profile",
            ));
        }
        let mut budget = ListingBudget::new(context);
        // Host snapshot paths are bounded separately from captured command output.
        budget.limit = 32_768 * 32 + 64;
        let location = canonical_location(Path::new(text), &mut budget)?;
        if !fs::metadata(&location)?.is_dir() {
            return Err(EngineError::new("initial location is not a directory"));
        }
        Ok(location)
    }
    #[cfg(not(windows))]
    {
        Ok(context.cwd.clone())
    }
}

fn canonical_location(path: &Path, budget: &mut ListingBudget) -> Result<PathBuf, EngineError> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetLongPathNameW(short: *const u16, long: *mut u16, length: u32) -> u32;
        }
        let text = path_text(path)?;
        budget.reserve(text.len().saturating_mul(8).saturating_add(32))?;
        let extended = format!("\\\\?\\{text}");
        let wide: Vec<_> = extended.encode_utf16().chain(Some(0)).collect();
        // SAFETY: input is NUL terminated; a null output queries required size.
        let size = unsafe { GetLongPathNameW(wide.as_ptr(), std::ptr::null_mut(), 0) };
        if size == 0 {
            return Err(io::Error::last_os_error().into());
        }
        budget.reserve((size as usize).saturating_mul(8))?;
        let mut output = vec![0u16; size as usize];
        // SAFETY: output has exactly the queried number of writable UTF-16 units.
        let written = unsafe { GetLongPathNameW(wide.as_ptr(), output.as_mut_ptr(), size) };
        if written == 0 {
            return Err(io::Error::last_os_error().into());
        }
        if written >= size {
            return Err(EngineError::new("canonical location changed during lookup"));
        }
        let text = String::from_utf16(&output[..written as usize])
            .map_err(|_| EngineError::new("location path cannot be represented as Unicode"))?;
        let text = text
            .strip_prefix("\\\\?\\")
            .ok_or_else(|| EngineError::new("unexpected canonical location namespace"))?;
        let mut text = text.to_owned();
        if text.as_bytes().get(1) == Some(&b':') {
            text[..1].make_ascii_uppercase();
        }
        Ok(PathBuf::from(text))
    }
    #[cfg(not(windows))]
    {
        budget.reserve(path.as_os_str().len().saturating_mul(2))?;
        Ok(path.to_owned())
    }
}

struct Entry {
    path: PathBuf,
    metadata: Metadata,
    key: Vec<u8>,
    name: String,
    order: usize,
}

fn read_command(name: &str) -> bool {
    matches!(name, "get-childitem" | "get-item" | "test-path")
}

enum PatternToken {
    Literal(u16),
    One,
    Many,
    Class(Vec<u16>),
}

struct LeafPattern {
    tokens: Vec<PatternToken>,
    fast: Option<(Vec<u16>, bool)>,
    culture: ListingCollator,
    work: PatternBudget,
}

impl LeafPattern {
    fn parse(pattern: &str, budget: &mut ListingBudget) -> Result<Self, EngineError> {
        let length = pattern.encode_utf16().count();
        if length > 1024 || pattern.contains(['/', ':', '\0']) {
            return Err(EngineError::new(
                "provider wildcard pattern exceeds its bounded component domain",
            ));
        }
        budget.reserve(length.saturating_mul(64).saturating_add(4096))?;
        let culture = pattern_culture()?;
        let fast = match pattern.find(['*', '?', '[', ']', '`']) {
            None => Some((pattern.encode_utf16().collect(), false)),
            Some(index) if index + 1 == pattern.len() && pattern.ends_with('*') => {
                Some((pattern[..index].encode_utf16().collect(), true))
            }
            _ => None,
        };
        let units: Vec<_> = pattern.encode_utf16().collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < units.len() {
            let unit = units[index];
            index += 1;
            match unit {
                42 => tokens.push(PatternToken::Many),
                63 => tokens.push(PatternToken::One),
                96 => {
                    if let Some(unit) = units.get(index) {
                        tokens.push(PatternToken::Literal(culture.lower(*unit)));
                        index += 1;
                    } else if units.len() != 1 {
                        tokens.push(PatternToken::Literal(96));
                    }
                }
                91 => {
                    let mut chars = Vec::new();
                    let mut first = true;
                    loop {
                        let Some(mut unit) = units.get(index).copied() else {
                            return Err(EngineError::new("unclosed wildcard character class"));
                        };
                        index += 1;
                        if unit == 93 && !first {
                            break;
                        }
                        let escaped = unit == 96;
                        if escaped {
                            unit = *units
                                .get(index)
                                .ok_or_else(|| EngineError::new("unclosed wildcard escape"))?;
                            index += 1;
                        }
                        chars.push((unit, unit == 45 && !escaped));
                        first = false;
                    }
                    let mut selected = Vec::new();
                    let mut cursor = 0;
                    while cursor < chars.len() {
                        let (start, end) = if cursor + 2 < chars.len() && chars[cursor + 1].1 {
                            let range = (chars[cursor].0, chars[cursor + 2].0);
                            cursor += 3;
                            range
                        } else {
                            let unit = chars[cursor].0;
                            cursor += 1;
                            (unit, unit)
                        };
                        if start > end {
                            return Err(EngineError::new("reversed wildcard character range"));
                        }
                        budget.reserve(
                            (usize::from(end) - usize::from(start) + 1).saturating_mul(4),
                        )?;
                        budget
                            .pattern
                            .reserve(usize::from(end) - usize::from(start) + 1, 1)?;
                        selected.extend((start..=end).map(|unit| culture.lower(unit)));
                    }
                    selected.sort_unstable();
                    selected.dedup();
                    tokens.push(PatternToken::Class(selected));
                }
                unit => tokens.push(PatternToken::Literal(culture.lower(unit))),
            }
        }
        Ok(Self {
            tokens,
            fast,
            culture,
            work: budget.pattern.clone(),
        })
    }

    fn matches(&self, name: &str) -> Result<bool, EngineError> {
        self.work.reserve(
            name.encode_utf16().count().saturating_add(1),
            self.tokens.len().saturating_add(1),
        )?;
        if let Some((pattern, prefix)) = &self.fast {
            return self.culture.affix(name, pattern, *prefix);
        }
        let mut states = vec![false; self.tokens.len() + 1];
        let mut next = vec![false; states.len()];
        states[0] = true;
        let closure = |states: &mut [bool]| {
            for (index, token) in self.tokens.iter().enumerate() {
                if states[index] && matches!(token, PatternToken::Many) {
                    states[index + 1] = true;
                }
            }
        };
        closure(&mut states);
        for unit in name.encode_utf16() {
            next.fill(false);
            let unit = self.culture.lower(unit);
            for (index, token) in self.tokens.iter().enumerate() {
                if !states[index] {
                    continue;
                }
                let matched = match token {
                    PatternToken::Many => {
                        next[index] = true;
                        false
                    }
                    PatternToken::One => true,
                    PatternToken::Literal(literal) => *literal == unit,
                    PatternToken::Class(chars) => chars.binary_search(&unit).is_ok(),
                };
                if matched {
                    next[index + 1] = true;
                }
            }
            closure(&mut next);
            std::mem::swap(&mut states, &mut next);
        }
        Ok(states[self.tokens.len()])
    }
}

// .NET FileSystemName.TranslateWin32Expression and MatchesWin32Expression:
// DOS_STAR does not consume the last dot, DOS_QM can be empty at a dot/end,
// and DOS_DOT can be empty only at the end. Character equality is ordinal,
// deliberately not the culture-sensitive WildcardPattern normalization above.
struct FilterPattern {
    tokens: Vec<u16>,
    work: PatternBudget,
}

impl FilterPattern {
    fn parse(pattern: &str, budget: &mut ListingBudget) -> Result<Self, EngineError> {
        let length = pattern.encode_utf16().count();
        if length > 1024 || pattern.contains(['\\', '/', ':', '\0']) {
            return Err(EngineError::new(
                "Win32 Filter exceeds its bounded component domain",
            ));
        }
        budget.reserve(length.saturating_mul(4).saturating_add(4096))?;
        if pattern.is_empty() || pattern == "*" || pattern == "*.*" {
            return Ok(Self {
                tokens: vec![42],
                work: budget.pattern.clone(),
            });
        }
        let units: Vec<_> = pattern.encode_utf16().collect();
        let mut tokens = Vec::new();
        for (index, unit) in units.iter().copied().enumerate() {
            match unit {
                63 => tokens.push(62),
                46 if index == units.len() - 1 && index > 0 && units[index - 1] == 42 => {
                    *tokens.last_mut().expect("preceding star exists") = 60;
                }
                46 if units
                    .get(index + 1)
                    .is_some_and(|unit| matches!(unit, 42 | 63)) =>
                {
                    tokens.push(34)
                }
                unit => tokens.push(unit),
            }
        }
        Ok(Self {
            tokens,
            work: budget.pattern.clone(),
        })
    }

    fn matches(&self, name: &str) -> Result<bool, EngineError> {
        self.work.reserve(
            name.encode_utf16().count().saturating_add(1),
            self.tokens.len().saturating_add(1),
        )?;
        let name: Vec<_> = name.encode_utf16().collect();
        let last_dot = name.iter().rposition(|unit| *unit == 46);
        let mut states = vec![false; name.len() + 1];
        states[0] = true;
        for token in &self.tokens {
            let mut next = vec![false; states.len()];
            for index in 0..states.len() {
                match token {
                    42 => next[index] = states[index] || (index > 0 && next[index - 1]),
                    60 => {
                        next[index] = states[index]
                            || (index > 0 && last_dot != Some(index - 1) && next[index - 1])
                    }
                    34 if index == name.len() => next[index] |= states[index],
                    34 if name[index] == 46 => next[index + 1] |= states[index],
                    62 if index == name.len() || name[index] == 46 => next[index] |= states[index],
                    62 if states[index] => next[index + 1] = true,
                    token if index < name.len() && ordinal_unit_equal(*token, name[index]) => {
                        next[index + 1] |= states[index]
                    }
                    _ => {}
                }
            }
            states = next;
        }
        Ok(states[name.len()])
    }
}

struct PathPattern {
    pattern: LeafPattern,
    include_pattern: Option<LeafPattern>,
    prefilter: Option<FilterPattern>,
    all: bool,
}

impl PathPattern {
    fn parse(
        text: &str,
        args: &BoundArgs,
        budget: &mut ListingBudget,
    ) -> Result<Self, EngineError> {
        // LocationGlobber converts MSH escaping before constructing its
        // WildcardPattern. This historical conversion is deliberately different
        // from the direct WildcardPattern used by Include/Exclude.
        let mut converted = String::new();
        let mut chars = text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '`' if chars.peek() == Some(&'`') => {
                    chars.next();
                    converted.push('`');
                }
                '`' => converted.push('\\'),
                '\\' => converted.push_str("\\\\"),
                ch => converted.push(ch),
            }
        }
        let pattern = LeafPattern::parse(&converted, budget)?;
        let include_pattern = text
            .contains('`')
            .then(|| LeafPattern::parse(text, budget))
            .transpose()?;
        let prefilter = if text.contains('`')
            || (!recursive(args)
                && args.get("filter").is_some_and(
                    |value| matches!(value, Value::String(value) if !value.is_empty()),
                )) {
            None
        } else {
            let converted = regex::Regex::new(r"\[.*?\]")
                .expect("fixed conversion regex")
                .replace_all(text, "?");
            Some(FilterPattern::parse(&converted, budget)?)
        };
        Ok(Self {
            pattern,
            include_pattern,
            prefilter,
            all: text == "*",
        })
    }

    fn matches(&self, name: &str) -> Result<bool, EngineError> {
        Ok(self
            .prefilter
            .as_ref()
            .map(|filter| filter.matches(name))
            .transpose()?
            .unwrap_or(true)
            && self.pattern.matches(name)?)
    }

    fn normalized(&self, name: &str) -> Result<bool, EngineError> {
        self.include_pattern
            .as_ref()
            .unwrap_or(&self.pattern)
            .matches(name)
    }
}

fn ordinal_unit_equal(left: u16, right: u16) -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn CompareStringOrdinal(
                left: *const u16,
                left_len: i32,
                right: *const u16,
                right_len: i32,
                ignore_case: i32,
            ) -> i32;
        }
        // SAFETY: both pointers refer to exactly one live UTF-16 code unit.
        unsafe { CompareStringOrdinal(&left, 1, &right, 1, 1) == 2 }
    }
    #[cfg(not(windows))]
    {
        left == right
            || (left < 128 && right < 128 && (left as u8).eq_ignore_ascii_case(&(right as u8)))
    }
}

struct ReadSource {
    path: PathBuf,
    pattern: Option<PathPattern>,
    globbed: bool,
}

pub(crate) fn has_provider_wildcards(text: &str) -> bool {
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '`' {
            chars.next();
        } else if matches!(ch, '*' | '?' | '[' | ']') {
            return true;
        }
    }
    false
}

pub(crate) fn provider_matches(
    pattern: &str,
    text: &str,
    context: &Context,
) -> Result<bool, EngineError> {
    let mut budget = ListingBudget::new(context);
    LeafPattern::parse(pattern, &mut budget)?.matches(text)
}

fn unescape_path(text: &str) -> String {
    let mut chars = text.chars();
    let mut result = String::new();
    while let Some(ch) = chars.next() {
        if ch == '`' {
            match chars.next() {
                Some(next) if matches!(next, '*' | '?' | '[' | ']' | '`') => result.push(next),
                Some(next) => {
                    result.push('`');
                    result.push(next);
                }
                None => result.push('`'),
            }
        } else {
            result.push(ch);
        }
    }
    result
}

fn provider_literal_path(text: &str, context: &Context) -> Result<PathBuf, EngineError> {
    let text = unescape_path(text);
    validate_path_text(&text.replace(['[', ']'], "_"))?;
    normalize_local_path(&text, context)
}

fn read_source(
    _name: &str,
    text: &str,
    args: &BoundArgs,
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<ReadSource, EngineError> {
    let literal = args.get("literalpath").is_some();
    if !literal && has_provider_wildcards(text) {
        let (parent, leaf) = text
            .rfind(['\\', '/'])
            .map_or((".", text), |index| (&text[..=index], &text[index + 1..]));
        return Ok(ReadSource {
            path: provider_literal_path(parent, context)?,
            pattern: Some(PathPattern::parse(leaf, args, budget)?),
            globbed: false,
        });
    }
    // Brackets are ordinary filename characters with -LiteralPath.
    if literal {
        validate_path_text(&text.replace(['[', ']'], "_"))?;
        return Ok(ReadSource {
            path: normalize_local_path(text, context)?,
            pattern: None,
            globbed: false,
        });
    }
    Ok(ReadSource {
        path: provider_literal_path(text, context)?,
        pattern: None,
        globbed: false,
    })
}

struct ReadQuery<'a> {
    args: &'a BoundArgs,
    context: &'a Context,
    budget: &'a mut ListingBudget,
    collator: Option<ListingCollator>,
    filter: Option<FilterPattern>,
    include: Vec<LeafPattern>,
    exclude: Vec<LeafPattern>,
    visited: usize,
    entries: Vec<Entry>,
    output: CommandOutput,
    resolving: bool,
    path_manual: bool,
    normalized_pattern: bool,
}

fn read_query(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<(Vec<Entry>, CommandOutput), EngineError> {
    if name != "get-childitem" {
        path_values(args, input, false)?;
    }
    let paths = listing_paths(args, input, context, budget)?;
    let filter = args
        .get("filter")
        .map(scalar_string)
        .transpose()?
        .map(|pattern| FilterPattern::parse(&pattern, budget))
        .transpose()?;
    let mut patterns = |parameter| -> Result<Vec<LeafPattern>, EngineError> {
        match args.get(parameter) {
            None => Ok(Vec::new()),
            Some(Value::Array(values)) => values
                .iter()
                .map(|value| LeafPattern::parse(&scalar_string(value)?, budget))
                .collect(),
            Some(value) => Ok(vec![LeafPattern::parse(&scalar_string(value)?, budget)?]),
        }
    };
    let include = patterns("include")?;
    let exclude = patterns("exclude")?;
    let collator = if name == "get-childitem"
        || (args.get("literalpath").is_none()
            && paths.iter().any(|path| has_provider_wildcards(path)))
    {
        Some(listing_profile(context)?)
    } else {
        None
    };
    let mut query = ReadQuery {
        args,
        context,
        budget,
        collator,
        filter,
        include,
        exclude,
        visited: 0,
        entries: Vec::new(),
        output: CommandOutput::default(),
        resolving: false,
        path_manual: false,
        normalized_pattern: false,
    };
    let mut sources = Vec::new();
    for path in paths {
        let mut group = Vec::new();
        let mut implicit_include = None;
        let parent_end = path.rfind(['\\', '/']);
        if args.get("literalpath").is_none()
            && parent_end.is_some_and(|end| has_provider_wildcards(&path[..end]))
        {
            let end = parent_end.unwrap();
            let leaf = &path[end + 1..];
            if leaf == "." || leaf == ".." {
                return Err(EngineError::new("unqualified intermediate wildcard suffix"));
            }
            for parent in query.parents(&path[..end], 0)? {
                if leaf.is_empty() {
                    group.push(ReadSource {
                        path: parent,
                        pattern: None,
                        globbed: true,
                    });
                    continue;
                }
                let mut source = read_source(name, leaf, args, context, query.budget)?;
                source.path = if source.pattern.is_some() {
                    parent
                } else {
                    parent.join(unescape_path(leaf))
                };
                source.globbed = true;
                group.push(source);
            }
            if recursive(args) && query.include.is_empty() && !leaf.is_empty() {
                let roots = query.resolve_roots(&group)?;
                if !roots.is_empty() && roots.iter().all(|entry| is_directory(&entry.metadata)) {
                    group = roots
                        .into_iter()
                        .map(|entry| ReadSource {
                            path: entry.path,
                            pattern: None,
                            globbed: true,
                        })
                        .collect();
                } else {
                    // NormalizePathForChildItemRecursion moves the final leaf
                    // into Include before globbing its parent. That parent glob
                    // can resolve files as well as directories.
                    let parent = &path[..end];
                    group.clear();
                    let split = parent.rfind(['\\', '/']);
                    if let Some(split) =
                        split.filter(|split| has_provider_wildcards(&parent[..*split]))
                    {
                        for root in query.parents(&parent[..split], 0)? {
                            let mut source = read_source(
                                name,
                                &parent[split + 1..],
                                args,
                                context,
                                query.budget,
                            )?;
                            source.path = if source.pattern.is_some() {
                                root
                            } else {
                                root.join(unescape_path(&parent[split + 1..]))
                            };
                            source.globbed = true;
                            group.push(source);
                        }
                    } else {
                        group.push(read_source(name, parent, args, context, query.budget)?);
                    }
                    implicit_include = Some(LeafPattern::parse(leaf, query.budget)?);
                }
            }
        } else {
            group.push(read_source(name, &path, args, context, query.budget)?);
        }
        sources.push((group, implicit_include));
    }
    for (group, implicit_include) in sources {
        let saved_include =
            implicit_include.map(|pattern| std::mem::replace(&mut query.include, vec![pattern]));
        let first = query.entries.len();
        for source in group {
            context.check_cancelled()?;
            query.path_manual = source.globbed && recursive(args);
            query.normalized_pattern = false;
            let metadata = fs::symlink_metadata(&source.path);
            match metadata {
                Ok(metadata)
                    if name == "test-path"
                        && source.pattern.is_some()
                        && !is_directory(&metadata) => {}
                Ok(metadata)
                    if source.pattern.is_some()
                        || (name == "get-childitem"
                            && is_directory(&metadata)
                            && (!source.globbed || recursive(args) || query.manual_objects())) =>
                {
                    if is_link(&metadata) {
                        return Err(EngineError::new(
                            "enumeration of a reparse-point root requires pwsh",
                        ));
                    }
                    if let Some(pattern) = source.pattern.as_ref().filter(|_| {
                        name == "get-childitem" && (recursive(args) || query.manual_objects())
                    }) {
                        if recursive(args)
                            && pattern.all
                            && (args.flag("file") || args.flag("directory"))
                            && !source.globbed
                        {
                            query.directory(&source.path, &source.path, None, 0)?;
                            continue;
                        }
                        let start = query.entries.len();
                        query.resolving = true;
                        query.directory(&source.path, &source.path, Some(pattern), 0)?;
                        query.resolving = false;
                        let matched: Vec<_> = query.entries.drain(start..).collect();
                        let all_directories = !matched.is_empty()
                            && matched.iter().all(|entry| is_directory(&entry.metadata));
                        if !recursive(args) || !query.include.is_empty() || all_directories {
                            query.path_manual = recursive(args);
                            for entry in matched {
                                if is_directory(&entry.metadata) {
                                    if is_link(&entry.metadata) {
                                        return Err(EngineError::new("engine wildcard recursion would follow a directory link"));
                                    }
                                    query.directory(&entry.path, &entry.path, None, 0)?;
                                } else if query.included(&entry.path, false)? {
                                    query.retain(
                                        &entry.path,
                                        &entry.metadata,
                                        file_name(&entry.path)?.into(),
                                    )?;
                                }
                            }
                            continue;
                        }
                        query.path_manual = source.globbed || !pattern.all;
                        query.normalized_pattern = true;
                    }
                    if query.manual_objects()
                        && !recursive(args)
                        && source.pattern.is_none()
                        && args.get("literalpath").is_none()
                        && !query.included(&source.path, false)?
                    {
                        continue;
                    }
                    query.directory(&source.path, &source.path, source.pattern.as_ref(), 0)?;
                }
                Ok(metadata) if name == "test-path" => {
                    query.retain(&source.path, &metadata, file_name(&source.path)?.into())?;
                }
                Ok(metadata) if selected(&metadata, args, &source.path) => {
                    // Provider -Filter applies to enumeration, not an explicit file.
                    if query.included(&source.path, false)?
                        && (!source.globbed
                            || recursive(args)
                            || query.matches(&source.path, None)?)
                    {
                        query.retain(&source.path, &metadata, file_name(&source.path)?.into())?;
                    }
                }
                Ok(_) if name == "get-item" => {
                    push_error(
                        &mut query.output,
                        &source.path,
                        "item is hidden; use -Force",
                        context,
                    )?;
                }
                Ok(_) => {}
                Err(error) if name == "test-path" && error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    listing_error(
                        &mut query.output,
                        &source.path,
                        error,
                        context,
                        query.budget,
                    )?;
                }
            }
        }
        if name == "test-path" {
            let kind = args.get("pathtype").map(scalar_string).transpose()?;
            let matched = &query.entries[first..];
            let all_containers =
                !matched.is_empty() && matched.iter().all(|entry| is_directory(&entry.metadata));
            let exists = !matched.is_empty()
                && match kind.as_deref().map(str::to_ascii_lowercase).as_deref() {
                    Some("leaf") => !all_containers,
                    Some("container") => all_containers,
                    _ => true,
                };
            query.entries.truncate(first);
            push_value(&mut query.output, Value::Bool(exists), context)?;
        }
        if let Some(include) = saved_include {
            query.include = include;
        }
    }
    Ok((query.entries, query.output))
}

impl ReadQuery<'_> {
    fn resolve_roots(&mut self, sources: &[ReadSource]) -> Result<Vec<Entry>, EngineError> {
        let start = self.entries.len();
        self.resolving = true;
        for source in sources {
            let metadata = fs::symlink_metadata(&source.path)?;
            if source.pattern.is_some() {
                if is_link(&metadata) {
                    return Err(EngineError::new(
                        "glob root would traverse a directory link",
                    ));
                }
                self.directory(&source.path, &source.path, source.pattern.as_ref(), 0)?;
            } else {
                self.retain(&source.path, &metadata, file_name(&source.path)?.into())?;
            }
        }
        self.resolving = false;
        Ok(self.entries.drain(start..).collect())
    }

    fn manual_objects(&self) -> bool {
        !self.resolving
            && !self.args.flag("name")
            && (self.path_manual || !self.include.is_empty() || !self.exclude.is_empty())
    }

    fn descend(&self, depth: usize) -> bool {
        !self.resolving && descend(self.args, depth)
    }

    fn selected(&self, metadata: &Metadata, path: &Path) -> bool {
        (self.resolving && recursive(self.args)) || selected(metadata, self.args, path)
    }

    fn parents(&mut self, text: &str, depth: usize) -> Result<Vec<PathBuf>, EngineError> {
        self.context.check_cancelled()?;
        if depth > self.context.limits.max_depth {
            return Err(EngineError::new(
                "filesystem path expansion depth limit exceeded",
            ));
        }
        if !has_provider_wildcards(text) {
            return Ok(vec![provider_literal_path(text, self.context)?]);
        }
        let (parent, leaf) = text
            .rfind(['\\', '/'])
            .map_or((".", text), |end| (&text[..=end], &text[end + 1..]));
        if leaf.is_empty() {
            return Err(EngineError::new(
                "unqualified intermediate wildcard component",
            ));
        }
        // Drop the trailing separator before recursively resolving the parent.
        let parent = if has_provider_wildcards(parent) {
            parent.trim_end_matches(['\\', '/'])
        } else {
            parent
        };
        if leaf == "." || leaf == ".." {
            let mut result: Vec<PathBuf> = Vec::new();
            for mut path in self.parents(parent, depth + 1)? {
                if leaf == ".." {
                    path.pop();
                }
                let mut duplicate = false;
                for existing in &result {
                    self.context.check_cancelled()?;
                    self.visited += 1;
                    if self.visited > self.context.limits.max_steps {
                        return Err(EngineError::new(
                            "relative glob de-duplication step limit exceeded",
                        ));
                    }
                    if component_equal(
                        &Component::Normal(existing.as_os_str()),
                        &Component::Normal(path.as_os_str()),
                    ) {
                        duplicate = true;
                        break;
                    }
                }
                if !duplicate {
                    result.push(path);
                }
            }
            return Ok(result);
        }
        let pattern = PathPattern::parse(leaf, self.args, self.budget)?;
        let mut result = Vec::new();
        for parent in self.parents(parent, depth + 1)? {
            let metadata = fs::symlink_metadata(&parent)?;
            if is_link(&metadata) {
                return Err(EngineError::new(
                    "intermediate reparse-point traversal requires pwsh",
                ));
            }
            let mut candidates = Vec::new();
            for entry in fs::read_dir(&parent)? {
                self.context.check_cancelled()?;
                self.visited += 1;
                if self.visited > self.context.limits.max_values
                    || self.visited > self.context.limits.max_steps
                {
                    return Err(EngineError::new(
                        "filesystem path expansion count limit exceeded",
                    ));
                }
                let entry = entry?;
                let metadata = entry.metadata()?;
                let name = entry.file_name();
                if !is_directory(&metadata)
                    || (!self.args.flag("force")
                        && !self.args.flag("hidden")
                        && hidden(&metadata, Path::new(&name)))
                    || !pattern.matches(path_text(Path::new(&name))?)?
                {
                    continue;
                }
                self.budget.reserve(
                    parent
                        .as_os_str()
                        .len()
                        .saturating_add(name.len())
                        .saturating_add(1)
                        .saturating_mul(8)
                        .saturating_add(256),
                )?;
                let path = entry.path();
                let key = self
                    .collator
                    .as_ref()
                    .ok_or_else(|| EngineError::new("missing path expansion collation"))?
                    .sort_key(file_name(&path)?, self.budget)?;
                candidates.push((path, key));
            }
            candidates.sort_by(|left, right| left.1.cmp(&right.1));
            result.extend(candidates.into_iter().map(|(path, _)| path));
        }
        Ok(result)
    }

    fn matches(&self, path: &Path, pattern: Option<&PathPattern>) -> Result<bool, EngineError> {
        let name = file_name(path)?;
        Ok(pattern
            .map(|pattern| {
                if self.normalized_pattern {
                    pattern.normalized(name)
                } else {
                    pattern.matches(name)
                }
            })
            .transpose()?
            .unwrap_or(true)
            && ((self.resolving && recursive(self.args))
                || (self
                    .filter
                    .as_ref()
                    .map(|filter| filter.matches(name))
                    .transpose()?
                    .unwrap_or(true)
                    && self.included(path, true)?)))
    }

    fn included(&self, path: &Path, enumerated: bool) -> Result<bool, EngineError> {
        if self.args.flag("name")
            && self.args.get("literalpath").is_some()
            && (!enumerated || !recursive(self.args))
        {
            return Ok(true);
        }
        let name = file_name(path)?;
        let mut include = self.include.is_empty();
        for pattern in &self.include {
            include |= pattern.matches(name)?;
        }
        for pattern in &self.exclude {
            if pattern.matches(name)? {
                return Ok(false);
            }
        }
        Ok(include)
    }

    fn retain(
        &mut self,
        path: &Path,
        metadata: &Metadata,
        name: String,
    ) -> Result<(), EngineError> {
        if self.entries.len() >= self.context.limits.max_values {
            return Err(EngineError::new("filesystem result count limit exceeded"));
        }
        reserve_listing_result(path, self.args, self.budget)?;
        self.budget.reserve(name.len())?;
        self.entries.push(Entry {
            path: path.into(),
            metadata: metadata.clone(),
            key: Vec::new(),
            name,
            order: 0,
        });
        Ok(())
    }
}

fn recursive(args: &BoundArgs) -> bool {
    args.get("recurse")
        .map_or(args.get("depth").is_some(), |_| args.flag("recurse"))
}

fn descend(args: &BoundArgs, depth: usize) -> bool {
    recursive(args)
        && args.get("depth").is_none_or(|limit| {
            limit
                .as_integer()
                .is_some_and(|limit| (depth as u64) < limit as u64)
        })
}

struct ListingBudget {
    shell_stream: bool,
    retained: usize,
    limit: usize,
    pattern: PatternBudget,
}

#[derive(Clone)]
struct PatternBudget {
    shell_stream: bool,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    steps: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    limit: usize,
}

impl PatternBudget {
    fn reserve(&self, names: usize, tokens: usize) -> Result<(), EngineError> {
        use std::sync::atomic::Ordering;
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(EngineError::new("filesystem pattern matching cancelled"));
        }
        let cost = names
            .checked_mul(tokens)
            .ok_or_else(|| EngineError::new("filesystem pattern step limit exceeded"))?;
        if self.shell_stream {
            return if cost <= self.limit {
                Ok(())
            } else {
                Err(EngineError::new("filesystem pattern step limit exceeded"))
            };
        }
        self.steps
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |steps| {
                steps.checked_add(cost).filter(|steps| *steps <= self.limit)
            })
            .map_err(|_| EngineError::new("filesystem pattern step limit exceeded"))?;
        Ok(())
    }
}

impl ListingBudget {
    fn new(context: &Context) -> Self {
        Self {
            shell_stream: false,
            retained: 0,
            limit: context.limits.max_output_bytes,
            pattern: PatternBudget {
                shell_stream: false,
                cancelled: context.cancelled.clone(),
                steps: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                limit: context.limits.max_steps,
            },
        }
    }

    fn reserve(&mut self, bytes: usize) -> Result<(), EngineError> {
        if bytes > self.limit.saturating_sub(self.retained) {
            return Err(EngineError::new(
                "filesystem listing retained-byte limit exceeded",
            ));
        }
        self.retained += bytes;
        Ok(())
    }
}

fn reserve_listing_argument(
    expr: &Expr,
    depth: usize,
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<(), EngineError> {
    context.check_cancelled()?;
    if depth > context.limits.max_depth {
        return Err(EngineError::new("filesystem argument depth limit exceeded"));
    }
    budget.reserve(std::mem::size_of::<Value>().saturating_mul(4))?;
    match expr {
        Expr::Literal(Value::Int32(_) | Value::Int(_) | Value::UInt64(_) | Value::Bool(_)) => {
            budget.reserve(std::mem::size_of::<Value>())
        }
        Expr::Literal(Value::String(value)) => budget.reserve(value.len()),
        Expr::Array(values) => {
            for value in values {
                reserve_listing_argument(value, depth + 1, context, budget)?;
            }
            Ok(())
        }
        Expr::Literal(Value::Array(values)) => {
            for value in values {
                context.check_cancelled()?;
                let Value::String(value) = value else {
                    return Err(EngineError::new("filesystem paths must be strings"));
                };
                budget.reserve(
                    std::mem::size_of::<Value>()
                        .saturating_mul(2)
                        .saturating_add(value.len()),
                )?;
            }
            Ok(())
        }
        _ => Err(EngineError::new(
            "filesystem source arguments must be static strings",
        )),
    }
}

fn listing_paths(
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<Vec<String>, EngineError> {
    let source = args
        .get("literalpath")
        .or_else(|| args.get("path"))
        .or_else(|| args.positional.first());
    let mut count = 0usize;
    let mut reserve = |path: &str| -> Result<(), EngineError> {
        context.check_cancelled()?;
        count = count.saturating_add(1);
        if count > context.limits.max_values || count > context.limits.max_steps {
            return Err(EngineError::new("filesystem path count limit exceeded"));
        }
        // Account before cloning source strings and constructing absolute paths.
        // The factor covers join/normalization temporaries and buffer growth.
        let path_bytes = context
            .cwd
            .as_os_str()
            .len()
            .saturating_add(path.len())
            .saturating_add(2);
        budget.reserve(
            path_bytes
                .saturating_mul(8)
                .saturating_add(std::mem::size_of::<PathBuf>().saturating_mul(4))
                .saturating_add(std::mem::size_of::<Value>().saturating_mul(4)),
        )
    };
    let mut reserve_value = |value: &Value| -> Result<(), EngineError> {
        match value {
            Value::String(path) => reserve(path),
            Value::Array(values) => {
                for value in values {
                    let Value::String(path) = value else {
                        return Err(EngineError::new("filesystem paths must be strings"));
                    };
                    reserve(path)?;
                }
                Ok(())
            }
            _ => Err(EngineError::new("filesystem paths must be strings")),
        }
    };
    if let Some(source) = source {
        reserve_value(source)?;
    } else if !input.is_empty() {
        for value in input {
            reserve_value(value)?;
        }
    } else {
        reserve(".")?;
    }
    path_values(args, input, true)
}

fn reserve_listing_result(
    path: &Path,
    args: &BoundArgs,
    budget: &mut ListingBudget,
) -> Result<(), EngineError> {
    let name_bytes = file_name(path)?.len();
    let vector_bytes = std::mem::size_of::<Value>().saturating_mul(4);
    let bytes = if args.flag("name") {
        vector_bytes.saturating_add(name_bytes)
    } else {
        // A BTreeMap allocates a node, not merely one pair per populated field.
        // Reserve conservatively for that node, field keys, and Vec capacity.
        let node_bytes = (std::mem::size_of::<String>()
            + std::mem::size_of::<Value>()
            + std::mem::size_of::<usize>())
        .saturating_mul(16);
        vector_bytes
            .saturating_add(node_bytes)
            .saturating_add(128)
            .saturating_add(name_bytes)
            .saturating_add(path_text(path)?.len())
    };
    budget.reserve(bytes)
}

fn listing_error(
    output: &mut CommandOutput,
    path: &Path,
    error: impl std::fmt::Display,
    context: &Context,
    budget: &mut ListingBudget,
) -> Result<(), EngineError> {
    let error = error.to_string();
    budget.reserve(
        path_text(path)?
            .len()
            .saturating_add(error.len())
            .saturating_add(2)
            .saturating_add(std::mem::size_of::<String>().saturating_mul(4)),
    )?;
    push_error(output, path, error, context)
}

struct ListingCollator {
    #[cfg(windows)]
    native: windows_icu::Collator,
}

pub(crate) fn ordering_keys(
    values: &[String],
    context: &Context,
) -> Result<Vec<Vec<u8>>, EngineError> {
    let collator = listing_profile(context)?;
    let mut budget = ListingBudget::new(context);
    values
        .iter()
        .map(|value| collator.sort_key(value, &mut budget))
        .collect()
}

impl ListingCollator {
    fn lower(&self, unit: u16) -> u16 {
        #[cfg(windows)]
        {
            self.native.lower(unit)
        }
        #[cfg(not(windows))]
        {
            unit
        }
    }

    fn affix(&self, name: &str, pattern: &[u16], prefix: bool) -> Result<bool, EngineError> {
        #[cfg(windows)]
        {
            self.native.affix(name, pattern, prefix)
        }
        #[cfg(not(windows))]
        {
            let _ = (name, pattern, prefix);
            Err(EngineError::new("Windows ICU is unavailable"))
        }
    }

    fn sort_key(&self, name: &str, budget: &mut ListingBudget) -> Result<Vec<u8>, EngineError> {
        #[cfg(windows)]
        {
            self.native.sort_key(name, budget)
        }
        #[cfg(not(windows))]
        {
            let _ = budget;
            Err(EngineError::new(
                "native Windows ICU collation is unavailable",
            ))
        }
    }
}

fn pattern_culture() -> Result<ListingCollator, EngineError> {
    #[cfg(windows)]
    {
        Ok(ListingCollator {
            native: windows_icu::Collator::open()?,
        })
    }
    #[cfg(not(windows))]
    {
        Err(EngineError::new("provider wildcards require Windows ICU"))
    }
}

#[cfg(windows)]
mod windows_icu {
    use super::{EngineError, ListingBudget};
    use std::ffi::{c_char, c_void};

    type Open = unsafe extern "C" fn(*const c_char, *mut i32) -> *mut c_void;
    type Close = unsafe extern "C" fn(*mut c_void);
    type SetAttribute = unsafe extern "C" fn(*mut c_void, i32, i32, *mut i32);
    type SortKey = unsafe extern "C" fn(*const c_void, *const u16, i32, *mut u8, i32) -> i32;
    type CollationVersion = unsafe extern "C" fn(*const c_void, *mut u8);
    type LibraryVersion = unsafe extern "C" fn(*mut u8);
    type Rules = unsafe extern "C" fn(*const c_void, *mut i32) -> *const u16;
    type OpenRules =
        unsafe extern "C" fn(*const u16, i32, i32, i32, *mut c_void, *mut i32) -> *mut c_void;
    type Normalizer = unsafe extern "C" fn(*mut i32) -> *const c_void;
    type RawDecomposition =
        unsafe extern "C" fn(*const c_void, i32, *mut u16, i32, *mut i32) -> i32;
    type Lower = unsafe extern "C" fn(i32) -> i32;
    type Compare = unsafe extern "C" fn(*const c_void, *const u16, i32, *const u16, i32) -> i32;
    type Elements = unsafe extern "C" fn(*const c_void, *const u16, i32, *mut i32) -> *mut c_void;
    type NextElement = unsafe extern "C" fn(*mut c_void, *mut i32) -> i32;
    type Strength = unsafe extern "C" fn(*const c_void) -> i32;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: *mut c_void, flags: u32) -> *mut c_void;
        fn GetProcAddress(module: *mut c_void, name: *const c_char) -> *mut c_void;
        fn FreeLibrary(module: *mut c_void) -> i32;
    }

    struct Module(*mut c_void);

    impl Module {
        fn load(name: &str) -> Result<Self, EngineError> {
            let name = name.encode_utf16().chain(Some(0)).collect::<Vec<_>>();
            // SAFETY: name is NUL-terminated. LOAD_LIBRARY_SEARCH_SYSTEM32
            // prevents the cwd or PATH from substituting a user-controlled DLL.
            let module = unsafe { LoadLibraryExW(name.as_ptr(), std::ptr::null_mut(), 0x800) };
            if module.is_null() {
                Err(EngineError::new(
                    "native Windows ICU library is unavailable",
                ))
            } else {
                Ok(Self(module))
            }
        }

        fn symbol(&self, name: &'static [u8]) -> Result<*mut c_void, EngineError> {
            // SAFETY: callers supply static NUL-terminated ASCII API names.
            let symbol = unsafe { GetProcAddress(self.0, name.as_ptr().cast()) };
            if symbol.is_null() {
                Err(EngineError::new(
                    "required native Windows ICU API is unavailable",
                ))
            } else {
                Ok(symbol)
            }
        }
    }

    impl Drop for Module {
        fn drop(&mut self) {
            // SAFETY: this Module owns one successful LoadLibraryExW reference.
            unsafe { FreeLibrary(self.0) };
        }
    }

    pub(super) struct Collator {
        _module: Module,
        handle: *mut c_void,
        close: Close,
        key: SortKey,
        lower: Lower,
        compare: Compare,
        elements: Elements,
        next_element: NextElement,
        close_elements: Close,
        strength: Strength,
    }

    impl Collator {
        pub(super) fn open() -> Result<Self, EngineError> {
            let module = Module::load("icu.dll")?;
            // SAFETY: these exported ICU C functions have the declared ABI.
            // The owned module remains loaded until after the collator closes.
            let (
                open,
                close,
                set,
                key,
                version,
                library_version,
                rules,
                open_rules,
                normalizer,
                raw,
            ) = unsafe {
                (
                    std::mem::transmute::<*mut c_void, Open>(module.symbol(b"ucol_open\0")?),
                    std::mem::transmute::<*mut c_void, Close>(module.symbol(b"ucol_close\0")?),
                    std::mem::transmute::<*mut c_void, SetAttribute>(
                        module.symbol(b"ucol_setAttribute\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, SortKey>(
                        module.symbol(b"ucol_getSortKey\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, CollationVersion>(
                        module.symbol(b"ucol_getVersion\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, LibraryVersion>(
                        module.symbol(b"u_getVersion\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, Rules>(module.symbol(b"ucol_getRules\0")?),
                    std::mem::transmute::<*mut c_void, OpenRules>(
                        module.symbol(b"ucol_openRules\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, Normalizer>(
                        module.symbol(b"unorm2_getNFKCInstance\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, RawDecomposition>(
                        module.symbol(b"unorm2_getRawDecomposition\0")?,
                    ),
                )
            };
            // SAFETY: ICU C exports have these signatures and module stays owned.
            let (lower, compare, elements, next_element, close_elements, strength) = unsafe {
                (
                    std::mem::transmute::<*mut c_void, Lower>(module.symbol(b"u_tolower\0")?),
                    std::mem::transmute::<*mut c_void, Compare>(module.symbol(b"ucol_strcoll\0")?),
                    std::mem::transmute::<*mut c_void, Elements>(
                        module.symbol(b"ucol_openElements\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, NextElement>(module.symbol(b"ucol_next\0")?),
                    std::mem::transmute::<*mut c_void, Close>(
                        module.symbol(b"ucol_closeElements\0")?,
                    ),
                    std::mem::transmute::<*mut c_void, Strength>(
                        module.symbol(b"ucol_getStrength\0")?,
                    ),
                )
            };
            let mut status = 0;
            // SAFETY: locale is static ASCII; status is writable and live.
            let handle = unsafe { open(c"en_US".as_ptr(), &mut status) };
            if handle.is_null() || status > 0 {
                if !handle.is_null() {
                    // SAFETY: open returned a non-null owned collator.
                    unsafe { close(handle) };
                }
                return Err(EngineError::new("native ICU en-US collator is unavailable"));
            }
            let mut collator = Self {
                _module: module,
                handle,
                close,
                key,
                lower,
                compare,
                elements,
                next_element,
                close_elements,
                strength,
            };
            let mut actual_version = [0u8; 4];
            let mut actual_library = [0u8; 4];
            // SAFETY: ICU writes exactly four bytes to each version buffer.
            unsafe {
                version(collator.handle, actual_version.as_mut_ptr());
                library_version(actual_library.as_mut_ptr());
            }
            // Verified against pinned pwsh 7.7.1/.NET 11: SortVersion.FullVersion
            // 31129 == little-endian [153,121,0,0], from Windows ICU 72.1.0.4.
            if actual_library != [72, 1, 0, 4] || actual_version != [153, 121, 0, 0] {
                return Err(EngineError::new(
                    "native ICU version is outside the verified pinned en-US profile",
                ));
            }
            let complete_rules = ignore_case_rules(collator.handle, rules, normalizer, raw)?;
            status = 0;
            // SAFETY: rules are live UTF-16. UCOL_DEFAULT normalization and
            // UCOL_SECONDARY strength match .NET's CloneCollatorWithOptions.
            let tailored = unsafe {
                open_rules(
                    complete_rules.as_ptr(),
                    complete_rules.len() as i32,
                    -1,
                    1,
                    std::ptr::null_mut(),
                    &mut status,
                )
            };
            if tailored.is_null() || status > 0 {
                if !tailored.is_null() {
                    // SAFETY: open_rules returned a separately owned collator.
                    unsafe { close(tailored) };
                }
                return Err(EngineError::new(
                    "native ICU .NET IgnoreCase tailoring failed",
                ));
            }
            // SAFETY: replace the old owned collator with the tailored one.
            unsafe { close(collator.handle) };
            collator.handle = tailored;
            status = 0;
            // .NET IgnoreCase selects secondary strength, retaining accents and
            // punctuation; case-level and numeric ordering stay off.
            for (attribute, value) in [(1, 21), (2, 16), (3, 16), (4, 16), (5, 1), (7, 16)] {
                // SAFETY: live collator, valid UColAttribute/Value constants,
                // and writable status. Configuration occurs before any use.
                unsafe { set(collator.handle, attribute, value, &mut status) };
            }
            if status > 0 {
                return Err(EngineError::new(
                    "native ICU IgnoreCase configuration failed",
                ));
            }
            Ok(collator)
        }

        pub(super) fn lower(&self, unit: u16) -> u16 {
            // SAFETY: ICU simple casing accepts every Unicode code point and
            // leaves surrogate code units unchanged, like TextInfo.ToLower(char).
            unsafe { (self.lower)(i32::from(unit)) as u16 }
        }

        pub(super) fn affix(
            &self,
            name: &str,
            pattern: &[u16],
            prefix: bool,
        ) -> Result<bool, EngineError> {
            let name: Vec<_> = name.encode_utf16().collect();
            if !prefix {
                // SAFETY: exact live UTF-16 spans and an owned collator.
                return Ok(unsafe {
                    (self.compare)(
                        self.handle,
                        pattern.as_ptr(),
                        pattern.len() as i32,
                        name.as_ptr(),
                        name.len() as i32,
                    ) == 0
                });
            }
            if pattern.is_empty() {
                return Ok(true);
            }
            let mut status = 0;
            // The simple affix algorithm mirrors .NET's ICU collation-element
            // prefix comparison, including the following-combining-mark check.
            // SAFETY: both UTF-16 buffers outlive both iterators.
            let left = unsafe {
                (self.elements)(
                    self.handle,
                    pattern.as_ptr(),
                    pattern.len() as i32,
                    &mut status,
                )
            };
            if left.is_null() || status > 0 {
                if !left.is_null() {
                    unsafe { (self.close_elements)(left) };
                }
                return Err(EngineError::new("ICU wildcard prefix iterator failed"));
            }
            let right = unsafe {
                (self.elements)(self.handle, name.as_ptr(), name.len() as i32, &mut status)
            };
            if right.is_null() || status > 0 {
                unsafe {
                    (self.close_elements)(left);
                    if !right.is_null() {
                        (self.close_elements)(right);
                    }
                }
                return Err(EngineError::new("ICU wildcard prefix iterator failed"));
            }
            let mask = if unsafe { (self.strength)(self.handle) } == 1 {
                -256i32
            } else {
                -1i32
            };
            let (mut advance_left, mut advance_right) = (true, true);
            let (mut a, mut b) = (0, 0);
            let result = loop {
                if advance_left {
                    a = unsafe { (self.next_element)(left, &mut status) };
                }
                if advance_right {
                    b = unsafe { (self.next_element)(right, &mut status) };
                }
                advance_left = true;
                advance_right = true;
                if status > 0 {
                    break Err(EngineError::new("ICU wildcard prefix comparison failed"));
                }
                if a == -1 {
                    break Ok(b == -1
                        || b == 0
                        || !((b as u32 & 0xffff0000) == 0 && (b & 0xff00) != 0));
                } else if a == 0 {
                    advance_right = false;
                } else if b == 0 {
                    advance_left = false;
                } else if (a & mask) != (b & mask) {
                    break Ok(false);
                }
            };
            // SAFETY: each successful open is closed exactly once.
            unsafe {
                (self.close_elements)(right);
                (self.close_elements)(left);
            }
            result
        }

        pub(super) fn sort_key(
            &self,
            name: &str,
            budget: &mut ListingBudget,
        ) -> Result<Vec<u8>, EngineError> {
            let utf16_length = name.encode_utf16().count();
            let length = i32::try_from(utf16_length)
                .map_err(|_| EngineError::new("filename exceeds native ICU length range"))?;
            budget.reserve(utf16_length.saturating_mul(4))?;
            let wide = name.encode_utf16().collect::<Vec<_>>();
            // SAFETY: ICU only reads the exact live UTF-16 input. A null output
            // with capacity zero queries the complete required key size.
            let needed =
                unsafe { (self.key)(self.handle, wide.as_ptr(), length, std::ptr::null_mut(), 0) };
            let needed = usize::try_from(needed)
                .ok()
                .filter(|needed| *needed > 0)
                .ok_or_else(|| EngineError::new("native ICU sort-key sizing failed"))?;
            budget.reserve(needed)?;
            let mut key = vec![0u8; needed];
            // SAFETY: output capacity is the queried size, within i32 range.
            let written = unsafe {
                (self.key)(
                    self.handle,
                    wide.as_ptr(),
                    length,
                    key.as_mut_ptr(),
                    needed as i32,
                )
            };
            if written != needed as i32 {
                return Err(EngineError::new("native ICU sort-key generation failed"));
            }
            drop(wide);
            budget.retained -= utf16_length.saturating_mul(4);
            Ok(key)
        }
    }

    fn ignore_case_rules(
        handle: *const c_void,
        get_rules: Rules,
        normalizer: Normalizer,
        raw: RawDecomposition,
    ) -> Result<Vec<u16>, EngineError> {
        let mut length = 0;
        // SAFETY: handle is live; ICU's returned rules remain owned by it.
        let base = unsafe { get_rules(handle, &mut length) };
        if !(0..=32768).contains(&length) || (length != 0 && base.is_null()) {
            return Err(EngineError::new("unsupported native ICU locale rules"));
        }
        let mut rules = Vec::with_capacity(length as usize + 3072);
        if length > 0 {
            // SAFETY: ICU supplies the exact valid UTF-16 rule span.
            rules.extend_from_slice(unsafe { std::slice::from_raw_parts(base, length as usize) });
        }
        let mut status = 0;
        // SAFETY: status is writable; ICU owns this immutable singleton.
        let nfkc = unsafe { normalizer(&mut status) };
        if nfkc.is_null() || status > 0 {
            return Err(EngineError::new(
                "native ICU normalization data is unavailable",
            ));
        }
        let decomposition = |character: u16| -> Result<Option<u16>, EngineError> {
            let mut buffer = [0u16; 8];
            let mut status = 0;
            // SAFETY: the immutable normalizer is live and buffer is writable.
            let count = unsafe {
                raw(
                    nfkc,
                    i32::from(character),
                    buffer.as_mut_ptr(),
                    8,
                    &mut status,
                )
            };
            if status > 0 || count > 8 {
                return Err(EngineError::new("native ICU decomposition lookup failed"));
            }
            match count {
                -1 => Ok(None),
                1 => Ok(Some(buffer[0])),
                // Precomposed voiced kana decompose into a base plus a mark.
                2 => Ok(Some(0)),
                _ => Err(EngineError::new("unsupported native ICU decomposition")),
            }
        };
        let mut unvoiced = 0;
        for character in (0x3041u16..=0x3096).chain(0x309d..=0x309e) {
            if decomposition(character)?.is_none() {
                relation(&mut rules, character, b'<' as u16, character + 0x60);
                unvoiced += 1;
            }
        }
        let mut pairs = 0;
        let mut fingerprint = 2_166_136_261u32;
        for (start, end) in [
            (0xff01u16, 0xff5e),
            (0xffe0, 0xffe6),
            (0xff61, 0xff9d),
            (0xffa0, 0xffbe),
            (0xffc2, 0xffc7),
            (0xffca, 0xffcf),
            (0xffd2, 0xffd7),
            (0xffda, 0xffdc),
        ] {
            for higher in start..=end {
                // .NET's width table excludes backslash and the halfwidth
                // prolonged-sound mark; both already differ at primary level.
                if matches!(higher, 0xff3c | 0xff70) {
                    continue;
                }
                let lower = decomposition(higher)?
                    .filter(|lower| *lower != 0)
                    .ok_or_else(|| EngineError::new("native ICU width mapping is unavailable"))?;
                for byte in lower.to_le_bytes().into_iter().chain(higher.to_le_bytes()) {
                    fingerprint = (fingerprint ^ u32::from(byte)).wrapping_mul(16_777_619);
                }
                relation(&mut rules, lower, b'<' as u16, higher);
                pairs += 1;
            }
        }
        // Exact public .NET width-map facts, checked without shipping a second
        // Unicode mapping table. Any ICU data mismatch fails closed.
        if pairs != 212 || fingerprint != 0x4103_2ae8 || unvoiced != 61 {
            return Err(EngineError::new(
                "native ICU width/kana data differs from the verified .NET profile",
            ));
        }
        for uppercase in 0xff21u16..=0xff3a {
            relation(&mut rules, uppercase + 0x20, b'=' as u16, uppercase);
        }
        relation(&mut rules, b'a' as u16, b'=' as u16, b'a' as u16);
        Ok(rules)
    }

    fn relation(rules: &mut Vec<u16>, left: u16, operator: u16, right: u16) {
        rules.push(b'&' as u16);
        if left <= 0x7f && (left as u8).is_ascii_punctuation() {
            rules.push(b'\\' as u16);
        }
        rules.extend([left, operator, right]);
    }

    impl Drop for Collator {
        fn drop(&mut self) {
            // SAFETY: handle is owned, initialized, and its module is live.
            unsafe { (self.close)(self.handle) };
        }
    }

    #[cfg(test)]
    pub(super) fn missing_library_is_rejected() -> bool {
        Module::load("native-pwsh-missing-icu-test.dll").is_err()
    }
}

fn listing_profile(context: &Context) -> Result<ListingCollator, EngineError> {
    for name in [
        "DOTNET_SYSTEM_GLOBALIZATION_USENLS",
        "DOTNET_SYSTEM_GLOBALIZATION_INVARIANT",
    ] {
        if context
            .env(name)
            .and_then(|value| value.to_str())
            .is_some_and(|value| value == "1" || value.eq_ignore_ascii_case("true"))
        {
            return Err(EngineError::new(
                "Get-ChildItem requires the en-US ICU globalization profile",
            ));
        }
    }
    for name in [
        "DOTNET_SYSTEM_GLOBALIZATION_APPLOCALICU",
        "DOTNET_ICU_VERSION_OVERRIDE",
    ] {
        if context.env(name).is_some_and(|value| !value.is_empty()) {
            return Err(EngineError::new(
                "Get-ChildItem requires the verified system Windows ICU profile",
            ));
        }
    }
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetUserDefaultLocaleName(name: *mut u16, count: i32) -> i32;
        }
        let mut name = [0u16; 85];
        // SAFETY: name points to a writable buffer of the supplied length.
        let count = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), name.len() as i32) };
        if count == 0
            || String::from_utf16(&name[..count as usize - 1])
                .map_or(true, |name| !name.eq_ignore_ascii_case("en-US"))
        {
            return Err(EngineError::new(
                "Get-ChildItem currently requires the en-US user locale",
            ));
        }
    }
    #[cfg(not(windows))]
    {
        return Err(EngineError::new(
            "Get-ChildItem collation is currently Windows/en-US ICU only",
        ));
    }
    #[cfg(windows)]
    {
        Ok(ListingCollator {
            native: windows_icu::Collator::open()?,
        })
    }
}

impl ReadQuery<'_> {
    fn directory(
        &mut self,
        root: &Path,
        path: &Path,
        pattern: Option<&PathPattern>,
        depth: usize,
    ) -> Result<(), EngineError> {
        let (mut entries, scratch_bytes) = self.directory_entries(path, depth)?;
        for entry in &entries {
            self.context.check_cancelled()?;
            if self.selected(&entry.metadata, &entry.path) && self.matches(&entry.path, pattern)? {
                let name = if recursive(self.args) {
                    path_text(entry.path.strip_prefix(root).map_err(|_| {
                        EngineError::new("filesystem result escaped its enumeration root")
                    })?)?
                } else {
                    file_name(&entry.path)?
                };
                self.retain(&entry.path, &entry.metadata, name.into())?;
            }
            if self.manual_objects()
                && self.descend(depth)
                && is_directory(&entry.metadata)
                && !is_link(&entry.metadata)
            {
                self.directory(root, &entry.path, pattern, depth + 1)?;
            }
        }
        if self.descend(depth) && !self.manual_objects() {
            if !self.args.flag("name") {
                // Provider object recursion visits directories in filesystem
                // enumeration order; engine -Name recursion uses collated names.
                entries.sort_by_key(|entry| entry.order);
            }
            for entry in &entries {
                if is_directory(&entry.metadata) && !is_link(&entry.metadata) {
                    self.directory(root, &entry.path, pattern, depth + 1)?;
                }
            }
        }
        drop(entries);
        self.budget.retained -= scratch_bytes;
        Ok(())
    }

    fn directory_entries(
        &mut self,
        path: &Path,
        depth: usize,
    ) -> Result<(Vec<Entry>, usize), EngineError> {
        self.context.check_cancelled()?;
        if depth > self.context.limits.max_depth {
            return Err(EngineError::new(
                "filesystem enumeration depth limit exceeded",
            ));
        }
        let iterator = match fs::read_dir(path) {
            Ok(iterator) => iterator,
            Err(error) => {
                listing_error(&mut self.output, path, error, self.context, self.budget)?;
                return Ok((Vec::new(), 0));
            }
        };
        let mut entries = Vec::new();
        let mut scratch_bytes = 0usize;
        for entry in iterator {
            self.context.check_cancelled()?;
            self.visited += 1;
            if !self.budget.shell_stream
                && (self.visited > self.context.limits.max_values
                    || self.visited > self.context.limits.max_steps)
            {
                return Err(EngineError::new(
                    "filesystem enumeration count limit exceeded",
                ));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    listing_error(&mut self.output, path, error, self.context, self.budget)?;
                    continue;
                }
            };
            let name = entry.file_name();
            let path_bytes = path
                .as_os_str()
                .len()
                .saturating_add(name.len())
                .saturating_add(1);
            // Metadata does not follow reparse points. Traversal eligibility is
            // independent of -File/-Directory/-Filter, which only select output.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.budget.reserve(path_bytes.saturating_mul(2))?;
                    listing_error(
                        &mut self.output,
                        &entry.path(),
                        error,
                        self.context,
                        self.budget,
                    )?;
                    continue;
                }
            };
            let visible = self.args.flag("force")
                || self.args.flag("hidden")
                || !hidden(&metadata, Path::new(&name));
            if visible && self.descend(depth) && is_directory(&metadata) && is_link(&metadata) {
                // -Name uses engine-side recursion, unlike object enumeration:
                // it can follow directory links even without -FollowSymlink.
                // Non-symlink reparse tags also have provider-specific traversal.
                if self.args.flag("name")
                    || self.manual_objects()
                    || !metadata.file_type().is_symlink()
                {
                    return Err(EngineError::new(
                        "recursive Name or unqualified reparse-point traversal requires pwsh",
                    ));
                }
            }
            let traverse = self.descend(depth) && is_directory(&metadata) && !is_link(&metadata);
            if !visible || (!traverse && !self.selected(&metadata, Path::new(&name))) {
                continue;
            }
            // Account for full-path/name buffers, the retained result copy,
            // Vec growth, and stable-sort scratch before allocation.
            let before = self.budget.retained;
            self.budget.reserve(
                path_bytes
                    .saturating_mul(6)
                    .saturating_add(name.len().saturating_mul(3))
                    .saturating_add(std::mem::size_of::<Entry>().saturating_mul(4)),
            )?;
            let path = entry.path();
            let key = self
                .collator
                .as_ref()
                .ok_or_else(|| {
                    EngineError::new("native ICU listing capability was not established")
                })?
                .sort_key(file_name(&path)?, self.budget)?;
            scratch_bytes += self.budget.retained - before;
            entries.push(Entry {
                path,
                metadata,
                key,
                name: String::new(),
                order: self.visited,
            });
        }
        entries.sort_by(|left, right| {
            is_directory(&right.metadata)
                .cmp(&is_directory(&left.metadata))
                .then_with(|| left.key.cmp(&right.key))
        });
        Ok((entries, scratch_bytes))
    }
}

fn push_value(
    output: &mut CommandOutput,
    value: Value,
    context: &Context,
) -> Result<(), EngineError> {
    if output.values.len() >= context.limits.max_values {
        return Err(EngineError::new("filesystem output count limit exceeded"));
    }
    output.values.push(value);
    Ok(())
}

fn push_error(
    output: &mut CommandOutput,
    path: &Path,
    error: impl std::fmt::Display,
    context: &Context,
) -> Result<(), EngineError> {
    if output.errors.len() >= context.limits.max_values {
        return Err(EngineError::new("filesystem error count limit exceeded"));
    }
    output.errors.push(format!("{}: {error}", path_text(path)?));
    Ok(())
}

fn path_command(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
) -> Result<CommandOutput, EngineError> {
    let paths = path_values(args, input, false)?;
    let mut output = CommandOutput::default();
    for path in paths {
        context.check_cancelled()?;
        validate_path_text(&path)?;
        let value = if name == "join-path" {
            let child = args.string("childpath", 1)?;
            validate_path_text(&child)?;
            #[cfg(windows)]
            let (path, child) = (path.replace('/', "\\"), child.replace('/', "\\"));
            if Path::new(&child)
                .components()
                .any(|component| matches!(component, Component::Prefix(_)))
            {
                return Err(EngineError::new("ChildPath must not specify a drive"));
            }
            // Unlike PathBuf::join, Join-Path keeps Path when ChildPath begins
            // with a separator.
            let child = child.trim_start_matches(['\\', '/']);
            path_text(&Path::new(&path).join(child))?.to_owned()
        } else {
            #[cfg(windows)]
            let path = path.replace('/', "\\");
            if matches!(path.rsplit(['\\', '/']).next(), Some("." | "..")) {
                return Err(EngineError::new(
                    "Split-Path with a terminal dot component is outside the native profile",
                ));
            }
            let path = Path::new(&path);
            if args.flag("leaf") {
                path.file_name()
                    .map(|name| {
                        name.to_str()
                            .ok_or_else(|| EngineError::new("non-Unicode path"))
                    })
                    .transpose()?
                    .unwrap_or(if path.has_root() {
                        path_text(path)?
                    } else {
                        ""
                    })
                    .to_owned()
            } else {
                path.parent()
                    .map(path_text)
                    .transpose()?
                    .unwrap_or("")
                    .to_owned()
            }
        };
        push_value(&mut output, Value::String(value), context)?;
    }
    Ok(output)
}

fn relative_path(base: &Path, target: &Path) -> Result<String, EngineError> {
    let base = base.components().collect::<Vec<_>>();
    let target_components = target.components().collect::<Vec<_>>();
    if base
        .first()
        .zip(target_components.first())
        .is_some_and(|(left, right)| !component_equal(left, right))
    {
        return Ok(path_text(target)?.to_owned());
    }
    let shared = base
        .iter()
        .zip(&target_components)
        .take_while(|(left, right)| component_equal(left, right))
        .count();
    let mut relative = PathBuf::new();
    if shared == base.len() {
        relative.push(".");
    } else {
        for _ in shared..base.len() {
            relative.push("..");
        }
    }
    for component in &target_components[shared..] {
        relative.push(component.as_os_str());
    }
    path_text(&relative).map(str::to_owned)
}

fn new_item(
    path: &Path,
    args: &BoundArgs,
    context: &Context,
    output: &mut CommandOutput,
) -> Result<(), EngineError> {
    let kind = args
        .get("itemtype")
        .map(scalar_string)
        .transpose()?
        .unwrap_or_else(|| "File".into());
    if !kind.eq_ignore_ascii_case("file") && !kind.eq_ignore_ascii_case("directory") {
        return Err(EngineError::new("ItemType must be File or Directory"));
    }
    let directory = kind.eq_ignore_ascii_case("directory");
    let existing = fs::symlink_metadata(path).ok();
    if existing.as_ref().is_some_and(is_link) {
        return push_error(
            output,
            path,
            "reparse-point mutation is not supported",
            context,
        );
    }
    if let Err(error) = reject_link_ancestors(path) {
        return push_error(output, path, error, context);
    }
    let result = if directory {
        if args.flag("force") || existing.is_none() {
            fs::create_dir_all(path)
        } else {
            fs::create_dir(path)
        }
    } else {
        if args.flag("force") {
            if let Some(parent) = path.parent() {
                if let Err(error) = fs::create_dir_all(parent) {
                    return push_error(output, path, error, context);
                }
            }
        }
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(args.flag("force"))
            .create_new(!args.flag("force"))
            .open(path)
            .map(|_| ())
    };
    match result {
        Ok(()) => push_value(
            output,
            item_record(path, &fs::symlink_metadata(path)?)?,
            context,
        ),
        Err(error) => push_error(output, path, error, context),
    }
}

fn reject_link_ancestors(path: &Path) -> io::Result<()> {
    for parent in path.ancestors().skip(1) {
        match fs::symlink_metadata(parent) {
            Ok(metadata) if is_link(&metadata) => {
                return Err(io::Error::other(
                    "mutation through a reparse-point ancestor is not supported",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn transfer(
    name: &str,
    source: &Path,
    args: &BoundArgs,
    context: &Context,
    output: &mut CommandOutput,
) -> Result<(), EngineError> {
    let metadata = match fs::symlink_metadata(source) {
        Ok(metadata) => metadata,
        Err(error) => return push_error(output, source, error, context),
    };
    if is_link(&metadata) {
        return push_error(
            output,
            source,
            "reparse-point mutation is not supported",
            context,
        );
    }
    if name == "copy-item" && is_directory(&metadata) {
        return push_error(
            output,
            source,
            "native Copy-Item supports files only; directory copy is not implemented",
            context,
        );
    }
    if name != "copy-item" && is_protected_removal(source, &context.cwd) {
        return push_error(
            output,
            source,
            "cannot move or rename the current directory or an ancestor",
            context,
        );
    }
    if hidden(&metadata, source) && !args.flag("force") {
        return push_error(output, source, "item is hidden; use -Force", context);
    }
    let mut destination = if name == "rename-item" {
        let new_name = args.string("newname", 1)?;
        validate_path_text(&new_name)?;
        if new_name.contains(['\\', '/', ':']) || new_name == "." || new_name == ".." {
            return Err(EngineError::new("NewName must be a single filename"));
        }
        source
            .parent()
            .ok_or_else(|| EngineError::new("cannot rename a filesystem root"))?
            .join(new_name)
    } else {
        local_path(&args.string("destination", 1)?, context)?
    };
    if let Err(error) =
        reject_link_ancestors(source).and_then(|_| reject_link_ancestors(&destination))
    {
        return push_error(output, source, error, context);
    }
    if let Ok(existing) = fs::symlink_metadata(&destination) {
        if is_link(&existing) {
            return push_error(
                output,
                &destination,
                "reparse-point mutation is not supported",
                context,
            );
        }
        if existing.is_dir() && name != "rename-item" {
            destination.push(
                source
                    .file_name()
                    .ok_or_else(|| EngineError::new("cannot transfer a filesystem root"))?,
            );
        }
    }
    if paths_equal(source, &destination) {
        return push_error(
            output,
            source,
            "source and destination are identical",
            context,
        );
    }
    if let Ok(existing) = fs::symlink_metadata(&destination) {
        if is_link(&existing)
            || existing.is_dir()
            || is_directory(&metadata)
            || (name != "copy-item" && !args.flag("force"))
        {
            return push_error(output, &destination, "destination already exists", context);
        }
        if args.flag("force") {
            if let Err(error) = clear_attributes(&destination, &existing, 1 | 2) {
                return push_error(output, &destination, error, context);
            }
        }
    }
    if name == "move-item" && args.flag("force") {
        if let Err(error) = clear_attributes(source, &metadata, 1 | 2) {
            return push_error(output, source, error, context);
        }
    }
    context.check_cancelled()?;
    let result = if name == "copy-item" {
        copy_file(source, &destination, context)
    } else {
        fs::rename(source, &destination)
    };
    context.check_cancelled()?;
    match result {
        Ok(()) => Ok(()),
        Err(error) => push_error(output, source, error, context),
    }
}

fn copy_file(source: &Path, destination: &Path, context: &Context) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::ffi::OsStrExt;
        type Progress = unsafe extern "system" fn(
            i64,
            i64,
            i64,
            i64,
            u32,
            u32,
            *mut c_void,
            *mut c_void,
            *mut c_void,
        ) -> u32;
        #[link(name = "kernel32")]
        extern "system" {
            fn CopyFileExW(
                source: *const u16,
                destination: *const u16,
                progress: Option<Progress>,
                data: *mut c_void,
                cancelled: *mut i32,
                flags: u32,
            ) -> i32;
        }
        unsafe extern "system" fn progress(
            _: i64,
            _: i64,
            _: i64,
            _: i64,
            _: u32,
            _: u32,
            _: *mut c_void,
            _: *mut c_void,
            data: *mut c_void,
        ) -> u32 {
            // SAFETY: CopyFileExW is synchronous; its data is a shared Context
            // reference kept live by copy_file until the callback has returned.
            let context = unsafe { &*data.cast::<Context>() };
            u32::from(context.check_cancelled().is_err())
        }
        let wide = |path: &Path| {
            path.as_os_str()
                .encode_wide()
                .chain(Some(0))
                .collect::<Vec<_>>()
        };
        let source = wide(source);
        let destination = wide(destination);
        // SAFETY: UTF-16 paths and the shared Context live for the complete
        // synchronous call; the callback does not mutate or retain Context.
        if unsafe {
            CopyFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                Some(progress),
                (context as *const Context).cast_mut().cast(),
                std::ptr::null_mut(),
                0,
            )
        } == 0
        {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(windows))]
    {
        let _ = context;
        fs::copy(source, destination).map(|_| ())
    }
}

fn clear_attributes(path: &Path, metadata: &Metadata, mask: u32) -> io::Result<()> {
    if !is_link(metadata) {
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            let attributes = metadata.file_attributes();
            if attributes & mask != 0 {
                set_attributes(path, attributes & !mask)?;
            }
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = mask;
            if metadata.permissions().readonly() {
                let mut permissions = metadata.permissions();
                permissions.set_mode(permissions.mode() | 0o200);
                fs::set_permissions(path, permissions)?;
            }
        }
    }
    Ok(())
}

#[cfg(windows)]
fn set_attributes(path: &Path, attributes: u32) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    #[link(name = "kernel32")]
    extern "system" {
        fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
    }
    let path = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    // SAFETY: path is a live NUL-terminated UTF-16 string.
    if unsafe { SetFileAttributesW(path.as_ptr(), attributes) } == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

fn restore_attributes(path: &Path, metadata: &Metadata) {
    if is_link(metadata) {
        return;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        let _ = set_attributes(path, metadata.file_attributes());
    }
    #[cfg(not(windows))]
    {
        let _ = fs::set_permissions(path, metadata.permissions());
    }
}

fn component_equal(left: &Component<'_>, right: &Component<'_>) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn CompareStringOrdinal(
                left: *const u16,
                left_len: i32,
                right: *const u16,
                right_len: i32,
                ignore_case: i32,
            ) -> i32;
        }
        let left = left.as_os_str().encode_wide().collect::<Vec<_>>();
        let right = right.as_os_str().encode_wide().collect::<Vec<_>>();
        // SAFETY: both UTF-16 buffers live for the call with exact lengths.
        unsafe {
            CompareStringOrdinal(
                left.as_ptr(),
                left.len() as i32,
                right.as_ptr(),
                right.len() as i32,
                1,
            ) == 2
        }
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn paths_equal(left: &Path, right: &Path) -> bool {
    let left = left.components().collect::<Vec<_>>();
    let right = right.components().collect::<Vec<_>>();
    left.len() == right.len()
        && left
            .iter()
            .zip(&right)
            .all(|(left, right)| component_equal(left, right))
}

fn is_protected_removal(path: &Path, cwd: &Path) -> bool {
    let path_components = path.components().collect::<Vec<_>>();
    let cwd_components = cwd.components().collect::<Vec<_>>();
    path.parent().is_none()
        || (path_components.len() <= cwd_components.len()
            && path_components
                .iter()
                .zip(&cwd_components)
                .all(|(left, right)| component_equal(left, right)))
}

#[allow(clippy::too_many_arguments)]
fn collect_removal(
    path: &Path,
    recurse: bool,
    force: bool,
    depth: usize,
    count: &mut usize,
    entries: &mut Vec<(PathBuf, Metadata)>,
    context: &Context,
    output: &mut CommandOutput,
) -> Result<(), EngineError> {
    context.check_cancelled()?;
    *count += 1;
    if *count > context.limits.max_values
        || *count > context.limits.max_steps
        || depth > context.limits.max_depth
    {
        entries.clear();
        return Err(EngineError::new(
            "filesystem removal count/depth limit exceeded",
        ));
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) => {
            entries.clear();
            return push_error(output, path, error, context);
        }
    };
    if let Err(error) = reject_link_ancestors(path) {
        entries.clear();
        return push_error(output, path, error, context);
    }
    #[cfg(windows)]
    let system = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 4 != 0
    };
    #[cfg(not(windows))]
    let system = false;
    if !force && (hidden(&metadata, path) || system || metadata.permissions().readonly()) {
        entries.clear();
        return push_error(
            output,
            path,
            "hidden/read-only item requires -Force",
            context,
        );
    }
    if is_directory(&metadata) && !is_link(&metadata) {
        let children = match fs::read_dir(path) {
            Ok(children) => children,
            Err(error) => {
                entries.clear();
                return push_error(output, path, error, context);
            }
        };
        for child in children {
            context.check_cancelled()?;
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    entries.clear();
                    return push_error(output, path, error, context);
                }
            };
            if !recurse {
                entries.clear();
                return push_error(
                    output,
                    path,
                    "nonempty directory requires explicit -Recurse",
                    context,
                );
            }
            let errors = output.errors.len();
            collect_removal(
                &child.path(),
                recurse,
                force,
                depth + 1,
                count,
                entries,
                context,
                output,
            )?;
            if output.errors.len() != errors {
                entries.clear();
                return Ok(());
            }
        }
    }
    entries.push((path.to_owned(), metadata));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let name = format!(
                "native-pwsh-filesystem-test-{}-{}",
                std::process::id(),
                NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed)
            );
            let root = std::env::temp_dir().join(name);
            fs::create_dir(&root).unwrap();
            let context = Context::current().unwrap();
            let root = canonical_location(&root, &mut ListingBudget::new(&context)).unwrap();
            Self(root)
        }

        fn context(&self) -> Context {
            let mut context = Context::current().unwrap();
            context.cwd = self.0.clone();
            context
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            // Only remove this fixture, created with create_dir (not create_dir_all).
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn arguments(path: &str, named: &[(&str, Value)]) -> BoundArgs {
        BoundArgs {
            positional: vec![Value::String(path.into())],
            named: named
                .iter()
                .map(|(key, value)| ((*key).into(), value.clone()))
                .collect(),
        }
    }

    #[test]
    fn singleton_filesystem_and_location_values_are_native_objects_not_hashtables() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let directory = execute("get-item", &arguments(".", &[]), &[], &mut context).unwrap();
        let [Value::Object(directory)] = directory.values.as_slice() else {
            panic!("a singleton directory must be one native object");
        };
        assert_eq!(directory.kind, ObjectKind::FileSystem);
        assert_eq!(directory.fields.len(), 3);
        assert!(!directory.fields.contains_key("Length"));
        assert!(!directory.fields.contains_key("Count"));
        fs::write(fixture.0.join("file"), b"data").unwrap();
        let file = execute("get-item", &arguments("file", &[]), &[], &mut context).unwrap();
        let [Value::Object(file)] = file.values.as_slice() else {
            panic!("a singleton file must be one native object");
        };
        assert_eq!(file.kind, ObjectKind::FileSystem);
        assert_eq!(file.fields.get("Length"), Some(&Value::Int(4)));
        let location = execute("get-location", &BoundArgs::default(), &[], &mut context).unwrap();
        let [Value::Object(location)] = location.values.as_slice() else {
            panic!("a singleton location must be one native object");
        };
        assert_eq!(location.kind, ObjectKind::PathInfo);
        assert_eq!(location.fields.len(), 2);
        assert!(!location.fields.contains_key("Length"));
        assert!(!location.fields.contains_key("Count"));
    }

    #[cfg(windows)]
    #[test]
    fn filesystem_display_uses_actual_metadata_without_expanding_script_properties() {
        use std::os::windows::fs::MetadataExt;
        fn assert_display(value: &Value, metadata: &Metadata) {
            let Value::Object(object) = value else {
                panic!("expected filesystem object");
            };
            assert_eq!(object.kind, ObjectKind::FileSystem);
            assert_eq!(
                object.display,
                Some(ObjectDisplay::FileSystem {
                    attributes: metadata.file_attributes(),
                    modified: metadata.modified().unwrap(),
                })
            );
            assert!(!object.fields.contains_key("Attributes"));
            assert!(!object.fields.contains_key("LastWriteTime"));
        }

        let fixture = Fixture::new();
        let mut context = fixture.context();
        if listing_profile(&context).is_err() {
            return;
        }
        context.cwd.push("résumé");
        fs::create_dir(&context.cwd).unwrap();
        let directory = execute(
            "new-item",
            &arguments("child", &[("itemtype", Value::String("Directory".into()))]),
            &[],
            &mut context,
        )
        .unwrap();
        assert!(directory.errors.is_empty());
        let directory_metadata = fs::symlink_metadata(context.cwd.join("child")).unwrap();
        let created = execute("new-item", &arguments("file.txt", &[]), &[], &mut context).unwrap();
        assert!(created.errors.is_empty());
        let path = context.cwd.join("file.txt");
        let created_metadata = fs::symlink_metadata(&path).unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(
            std::fs::FileTimes::new().set_modified(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_704_135_840),
            ),
        )
        .unwrap();
        drop(file);
        let attributes = created_metadata.file_attributes();
        set_attributes(&path, attributes | 1 | 2).unwrap();
        let expected = fs::symlink_metadata(&path).unwrap();
        let queried = execute(
            "get-item",
            &arguments("file.txt", &[("force", Value::Bool(true))]),
            &[],
            &mut context,
        )
        .unwrap();
        let listed = execute(
            "get-childitem",
            &BoundArgs {
                named: BTreeMap::from([("force".into(), Value::Bool(true))]),
                ..Default::default()
            },
            &[],
            &mut context,
        )
        .unwrap();
        set_attributes(&path, attributes).unwrap();
        assert_display(&directory.values[0], &directory_metadata);
        assert_display(&created.values[0], &created_metadata);
        assert!(queried.errors.is_empty());
        assert_display(&queried.values[0], &expected);
        assert!(listed.errors.is_empty());
        assert_eq!(listed.values.len(), 2);
        assert_display(&listed.values[0], &directory_metadata);
        assert_display(&listed.values[1], &expected);
        assert_eq!(
            listed.values[1].property("FullName"),
            Some(&Value::String(path_text(&path).unwrap().to_owned()))
        );
    }

    #[cfg(windows)]
    #[test]
    fn location_globs_change_only_context_and_obey_limits() {
        let fixture = Fixture::new();
        let host_cwd = std::env::current_dir().unwrap();
        let mut context = fixture.context();
        let environment = context.environment.clone();
        fs::create_dir(fixture.0.join("child-one")).unwrap();
        let args = arguments("child-*", &[]);
        let output = execute("set-location", &args, &[], &mut context).unwrap();
        assert!(output.error_records.is_empty());
        assert_eq!(context.cwd, fixture.0.join("child-one"));
        execute("set-location", &arguments("..", &[]), &[], &mut context).unwrap();
        fs::create_dir(fixture.0.join("child-two")).unwrap();
        let command = Command {
            name: "set-location".into(),
            arguments: vec![Argument::Positional(Expr::Literal(Value::String(
                "child-*".into(),
            )))],
        };
        let limits = context.limits.clone();
        context.limits.max_values = 1;
        assert!(validate(&command, &context).is_err());
        assert!(execute("set-location", &args, &[], &mut context).is_err());
        context.limits = limits.clone();
        context.limits.max_steps = 1;
        assert!(validate(&command, &context).is_err());
        assert!(execute("set-location", &args, &[], &mut context).is_err());
        context.limits = limits.clone();
        context.limits.max_output_bytes = 128;
        assert!(validate(&command, &context).is_err());
        assert!(execute("set-location", &args, &[], &mut context).is_err());
        context.limits = limits;
        context.cancelled.store(true, Ordering::Relaxed);
        assert!(validate(&command, &context).is_err());
        assert!(execute("set-location", &args, &[], &mut context).is_err());
        assert_eq!(context.cwd, fixture.0);
        assert_eq!(context.environment, environment);
        assert_eq!(std::env::current_dir().unwrap(), host_cwd);
    }

    #[test]
    fn records_and_location_preserve_unicode_without_chdir() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        let original = std::env::current_dir().unwrap();
        let result = execute(
            "new-item",
            &arguments("résumé", &[("itemtype", Value::String("Directory".into()))]),
            &[],
            &mut context,
        )
        .unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            result.values[0].property("Name"),
            Some(&Value::String("résumé".into()))
        );
        assert_eq!(
            result.values[0].property("PSIsContainer"),
            Some(&Value::Bool(true))
        );
        assert!(result.values[0].property("Length").is_none());
        execute("set-location", &arguments("résumé", &[]), &[], &mut context).unwrap();
        assert_eq!(std::env::current_dir().unwrap(), original);
        let result = execute("get-location", &BoundArgs::default(), &[], &mut context).unwrap();
        assert_eq!(
            result.values[0].property("Path"),
            Some(&Value::String(
                path_text(&fixture.0.join("résumé")).unwrap().into()
            ))
        );
    }

    #[test]
    fn test_path_types_and_nonterminating_missing_item() {
        let fixture = Fixture::new();
        fs::write(fixture.0.join("data.txt"), b"three").unwrap();
        let mut context = fixture.context();
        for (path, kind, expected) in [
            ("data.txt", "Leaf", true),
            ("data.txt", "Container", false),
            (".", "Container", true),
            ("missing", "Any", false),
        ] {
            let output = execute(
                "test-path",
                &arguments(path, &[("pathtype", Value::String(kind.into()))]),
                &[],
                &mut context,
            )
            .unwrap();
            assert_eq!(output.values, vec![Value::Bool(expected)]);
        }
        let output = execute("get-item", &arguments("missing", &[]), &[], &mut context).unwrap();
        assert!(output.values.is_empty());
        assert_eq!(output.errors.len(), 1);
        let output = execute("get-item", &arguments("data.txt", &[]), &[], &mut context).unwrap();
        assert_eq!(output.values[0].property("Length"), Some(&Value::Int(5)));
    }

    #[test]
    fn lexical_paths_reject_other_providers_and_do_not_resolve_symlinks() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        for path in [
            "env:PATH",
            "HKLM:\\Software",
            "C:relative",
            "a`?.txt",
            "\\\\server\\share",
        ] {
            assert!(execute("get-item", &arguments(path, &[]), &[], &mut context).is_err());
        }
        #[cfg(windows)]
        for root in [r"F:\", r"F:\\", r"F:\\\", "F:////"] {
            assert_eq!(local_path(root, &context).unwrap(), Path::new(r"F:\"));
        }
        let args = BoundArgs {
            positional: vec![
                Value::String("parent".into()),
                Value::String("child".into()),
            ],
            ..Default::default()
        };
        let output = execute("join-path", &args, &[], &mut context).unwrap();
        assert_eq!(
            output.values,
            vec![Value::String(
                path_text(&Path::new("parent").join("child"))
                    .unwrap()
                    .into()
            )]
        );
        let output = execute(
            "split-path",
            &arguments("parent", &[("leaf", Value::Bool(true))]),
            &[],
            &mut context,
        )
        .unwrap();
        assert_eq!(output.values, vec![Value::String("parent".into())]);
    }

    #[test]
    fn name_comparison_proof_excludes_controls_without_restricting_listing() {
        assert!(name_is_printable_ascii("ordinary notes'~.txt"));
        for name in [
            "control\u{1}.txt",
            "tab\t.txt",
            "newline\n.txt",
            "delete\u{7f}.txt",
            "café.txt",
        ] {
            assert!(!name_is_printable_ascii(name));
        }
    }

    #[cfg(windows)]
    #[test]
    fn native_icu_sort_profile_is_not_ordinal_and_fails_closed() {
        let context = Context::current().unwrap();
        let collator = listing_profile(&context).unwrap();
        let mut budget = ListingBudget::new(&context);
        let mut names = ["ab", "a.b", "a-b", "a_b", "Z", "alpha", "A"].to_vec();
        names.sort_by_key(|name| collator.sort_key(name, &mut budget).unwrap());
        assert_eq!(names, ["A", "a_b", "a-b", "a.b", "ab", "alpha", "Z"]);
        assert!(collator.sort_key("résumé.txt", &mut budget).is_ok());
        assert!(windows_icu::missing_library_is_rejected());
        let mut unsupported = context.clone();
        unsupported.set_env("DOTNET_SYSTEM_GLOBALIZATION_USENLS", Some("1".into()));
        assert!(listing_profile(&unsupported).is_err());
        unsupported.set_env("DOTNET_SYSTEM_GLOBALIZATION_USENLS", None);
        unsupported.set_env(
            "DOTNET_SYSTEM_GLOBALIZATION_APPLOCALICU",
            Some("different-icu".into()),
        );
        assert!(listing_profile(&unsupported).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn native_icu_unicode_sort_keys_match_pinned_powershell_ignore_case() {
        let fixture = Fixture::new();
        let names = [
            "a.txt",
            "a b.txt",
            "a'b.txt",
            "a_b.txt",
            "a-b.txt",
            "a.b.txt",
            "$cash.txt",
            "(notes).txt",
            "[notes].txt",
            "!notes.txt",
            "café",
            "cafe\u{301}",
            "résumé",
            "資料",
            "漢字",
            "🦀",
            "AB",
            "ＡＢ",
            "かな",
            "カナ",
            "ｶﾅ",
            "が",
            "ガ",
            "ｶﾞ",
            "ば",
            "ぱ",
            "ﾊﾞ",
            "ﾊﾟ",
            "ー",
            "ｰ",
            "Ａａ",
            "ａａ",
            "ﾠ",
            "ㅤ",
            "￥",
            "¥",
        ];
        let literals = names
            .iter()
            .map(|name| format!("'{}'", name.replace('\'', "''")))
            .collect::<Vec<_>>()
            .join(",");
        let script = format!(
            "$ErrorActionPreference='Stop';\
             if($PSVersionTable.PSVersion.ToString() -ne '7.7.1'){{throw 'pinned pwsh required'}};\
             $c=[Globalization.CultureInfo]::GetCultureInfo('en-US').CompareInfo;\
             if($c.Version.FullVersion -ne 31129){{throw 'pinned ICU sort version required'}};\
             @({literals}) | ForEach-Object {{\
             [Convert]::ToHexString($c.GetSortKey($_,[Globalization.CompareOptions]::IgnoreCase).KeyData)}}"
        );
        let oracle = std::env::var_os("PWSH_TEST_ORACLE")
            .or_else(|| std::env::var_os("NATIVE_PWSH_TEST_PWSH"))
            .unwrap_or_else(|| "pwsh".into());
        let reference = std::process::Command::new(oracle)
            .current_dir(&fixture.0)
            .env("TEMP", &fixture.0)
            .env("TMP", &fixture.0)
            .env(
                "PSModuleAnalysisCachePath",
                fixture.0.join("powershell-module-analysis-cache"),
            )
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &script,
            ])
            .output()
            .expect("pinned pwsh 7.7.1 is required for the paired ICU oracle");
        assert!(
            reference.status.success(),
            "reference ICU oracle failed: {}",
            String::from_utf8(reference.stderr).unwrap()
        );
        let keys = String::from_utf8(reference.stdout).unwrap();
        let expected = keys.lines().collect::<Vec<_>>();
        assert_eq!(expected.len(), names.len());
        let context = Context::current().unwrap();
        let collator = listing_profile(&context).unwrap();
        let mut budget = ListingBudget::new(&context);
        for (name, expected) in names.iter().zip(expected) {
            let actual = collator
                .sort_key(name, &mut budget)
                .unwrap()
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<String>();
            assert_eq!(
                actual, expected,
                "native ICU sort-key mismatch for {name:?}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn hidden_unicode_names_do_not_change_visible_listing_eligibility() {
        use std::os::windows::fs::MetadataExt;
        let fixture = Fixture::new();
        let mut context = fixture.context();
        fs::write(fixture.0.join("visible notes.txt"), b"x").unwrap();
        let hidden_path = fixture.0.join("隠し資料");
        fs::create_dir(&hidden_path).unwrap();
        let attributes = fs::symlink_metadata(&hidden_path)
            .unwrap()
            .file_attributes();
        set_attributes(&hidden_path, attributes | 2 | 4).unwrap();
        let command = Command {
            name: "get-childitem".into(),
            arguments: vec![],
        };
        validate(&command, &context).unwrap();
        validate_display(&command, &context).unwrap();
        assert!(names_are_ascii(&command, &context).unwrap());
        let visible = execute("get-childitem", &BoundArgs::default(), &[], &mut context).unwrap();
        assert_eq!(visible.values.len(), 1);
        let forced = Command {
            name: "get-childitem".into(),
            arguments: vec![Argument::Named("force".into(), None)],
        };
        let unicode_proof = names_are_ascii(&forced, &context).unwrap();
        let all = execute(
            "get-childitem",
            &BoundArgs {
                named: BTreeMap::from([("force".into(), Value::Bool(true))]),
                ..Default::default()
            },
            &[],
            &mut context,
        )
        .unwrap();
        set_attributes(&hidden_path, attributes).unwrap();
        assert!(!unicode_proof);
        assert_eq!(all.values.len(), 2);
        assert_eq!(
            all.values[0].property("Name"),
            Some(&Value::String("隠し資料".into()))
        );
    }

    #[cfg(windows)]
    #[test]
    fn listing_groups_directories_filters_hidden_and_honors_limits() {
        use std::os::windows::fs::MetadataExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn SetFileAttributesW(path: *const u16, attributes: u32) -> i32;
        }
        use std::os::windows::ffi::OsStrExt;
        let fixture = Fixture::new();
        let mut context = fixture.context();
        if listing_profile(&context).is_err() {
            return;
        }
        fs::create_dir(fixture.0.join("z-dir")).unwrap();
        for name in ["a.txt", "a-b", "a_b", "hidden"] {
            fs::write(fixture.0.join(name), b"x").unwrap();
        }
        let hidden_path = fixture.0.join("hidden");
        let name = hidden_path
            .as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let attributes = fs::metadata(&hidden_path).unwrap().file_attributes();
        // SAFETY: name is a live NUL-terminated UTF-16 path.
        assert_ne!(
            unsafe { SetFileAttributesW(name.as_ptr(), attributes | 2) },
            0
        );
        let args = BoundArgs {
            named: BTreeMap::from([("name".into(), Value::Bool(true))]),
            ..Default::default()
        };
        let output = execute("get-childitem", &args, &[], &mut context).unwrap();
        assert_eq!(
            output.values,
            ["z-dir", "a_b", "a-b", "a.txt"].map(|v| Value::String(v.into()))
        );
        let mut hidden_args = args.clone();
        hidden_args.named.insert("hidden".into(), Value::Bool(true));
        let output = execute("get-childitem", &hidden_args, &[], &mut context).unwrap();
        assert_eq!(output.values, [Value::String("hidden".into())]);
        context.limits.max_values = 1;
        assert!(execute("get-childitem", &args, &[], &mut context).is_err());
        // Restore attributes before the fixture destructor.
        assert_ne!(unsafe { SetFileAttributesW(name.as_ptr(), attributes) }, 0);
    }

    #[cfg(windows)]
    #[test]
    fn listing_byte_budget_bounds_sort_buffers_and_object_results_before_collection() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        if listing_profile(&context).is_err() {
            return;
        }
        for index in 0..12 {
            fs::write(
                fixture
                    .0
                    .join(format!("small-ordinary-fixture-file-{index}.txt")),
                b"x",
            )
            .unwrap();
        }
        for name_only in [false, true] {
            let args = BoundArgs {
                named: BTreeMap::from([("name".into(), Value::Bool(name_only))]),
                ..Default::default()
            };
            let command = Command {
                name: "get-childitem".into(),
                arguments: vec![Argument::Named(
                    "name".into(),
                    Some(Expr::Literal(Value::Bool(name_only))),
                )],
            };
            context.limits.max_output_bytes = 4096;
            let runtime = execute("get-childitem", &args, &[], &mut context)
                .err()
                .expect("small retained-byte budget must fail independently of value count");
            assert!(runtime.message.contains("retained-byte limit"), "{runtime}");
            let preflight = validate(&command, &context)
                .expect_err("known listing byte overflow must reject before execution");
            assert!(
                preflight.reason.contains("retained-byte limit"),
                "{preflight}"
            );
            context.limits.max_output_bytes = 128 * 1024;
            validate(&command, &context).unwrap();
            let output = execute("get-childitem", &args, &[], &mut context).unwrap();
            assert!(output.errors.is_empty());
            assert_eq!(output.values.len(), 12);
        }
    }

    #[cfg(windows)]
    #[test]
    fn streaming_listing_releases_directory_buffers_at_an_exact_live_byte_boundary() {
        let fixture = Fixture::new();
        for directory in 0..16 {
            let path = fixture.0.join(format!("directory-{directory:02}"));
            fs::create_dir(&path).unwrap();
            for file in 0..4 {
                fs::write(path.join(format!("file-{file}.txt")), b"x").unwrap();
            }
        }
        let mut context = fixture.context();
        let args = arguments(".", &[("recurse", Value::Bool(true))]);
        let command = Command {
            name: "get-childitem".into(),
            arguments: vec![Argument::Named("recurse".into(), None)],
        };
        let expected = execute("get-childitem", &args, &[], &mut context)
            .unwrap()
            .values;
        assert_eq!(expected.len(), 80);
        context.limits.max_output_bytes = 64 * 1024;
        assert!(validate(&command, &context)
            .unwrap_err()
            .reason
            .contains("retained-byte"));
        assert!(validate_stream_display(&command, &context).unwrap());
        let mut actual = Vec::new();
        let mut source = ChildItemSource::new(args, &context).unwrap();
        while let Some(event) = source.next(&context).unwrap() {
            match event {
                ChildItemEvent::Value(value) => actual.push(value),
                ChildItemEvent::Error(error) => panic!("{error}"),
            }
        }
        for property in ["Name", "FullName", "PSIsContainer"] {
            assert_eq!(
                actual
                    .iter()
                    .map(|value| value.property(property))
                    .collect::<Vec<_>>(),
                expected
                    .iter()
                    .map(|value| value.property(property))
                    .collect::<Vec<_>>(),
                "{property}"
            );
        }

        let (mut low, mut high) = (0, context.limits.max_output_bytes);
        while low < high {
            let middle = low + (high - low) / 2;
            context.limits.max_output_bytes = middle;
            if validate_stream_display(&command, &context).is_ok() {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        context.limits.max_output_bytes = low;
        assert!(validate_stream_display(&command, &context).unwrap());
        context.limits.max_output_bytes = low - 1;
        let error = validate_stream_display(&command, &context).unwrap_err();
        assert!(error.reason.contains("retained-byte"), "{error}");
        context.limits.max_output_bytes = 64 * 1024;
        context.limits.max_values = 79;
        assert!(validate_stream_display(&command, &context)
            .unwrap_err()
            .reason
            .contains("count"));
        context.limits.max_values = 100_000;
        context.limits.max_steps = 79;
        assert!(validate_stream_display(&command, &context)
            .unwrap_err()
            .reason
            .contains("count"));
        context.limits.max_steps = 1_000_000;
        context.limits.max_depth = 0;
        assert!(validate_stream_display(&command, &context)
            .unwrap_err()
            .reason
            .contains("depth"));
    }

    #[cfg(windows)]
    #[test]
    fn childitem_source_pulls_one_sorted_directory_before_descending_and_checks_cancellation() {
        let fixture = Fixture::new();
        for directory in ["b", "a"] {
            let path = fixture.0.join(directory);
            fs::create_dir(&path).unwrap();
            fs::write(path.join("leaf.txt"), b"payload").unwrap();
        }
        let context = fixture.context();
        let mut source =
            ChildItemSource::new(arguments(".", &[("recurse", Value::Bool(true))]), &context)
                .unwrap();
        for name in ["a", "b"] {
            let Some(ChildItemEvent::Value(value)) = source.next(&context).unwrap() else {
                panic!()
            };
            assert_eq!(value.property("Name"), Some(&Value::String(name.into())));
            assert_eq!(
                source.visited, 2,
                "consumer has not requested any child directory yet"
            );
            assert_eq!(source.frames.len(), 1);
        }
        fs::remove_dir_all(fixture.0.join("a")).unwrap();
        let mut errors = 0;
        let mut leaves = 0;
        while let Some(event) = source.next(&context).unwrap() {
            match event {
                ChildItemEvent::Value(value) => {
                    assert_eq!(
                        value.property("Name"),
                        Some(&Value::String("leaf.txt".into()))
                    );
                    leaves += 1;
                }
                ChildItemEvent::Error(message) => {
                    assert!(message.contains("\\a:"), "{message}");
                    errors += 1;
                }
            }
        }
        assert_eq!((leaves, errors, source.visited), (1, 1, 3));
        assert!(source.frames.is_empty());
        let visited = source.visited;
        context.cancelled.store(true, Ordering::Relaxed);
        assert!(source
            .next(&context)
            .err()
            .unwrap()
            .message
            .contains("cancel"));
        assert_eq!(source.visited, visited);
    }

    #[cfg(windows)]
    #[test]
    fn childitem_source_rechecks_queued_directories_before_following_replacements() {
        let fixture = Fixture::new();
        let child = fixture.0.join("child");
        fs::create_dir(&child).unwrap();
        let context = fixture.context();
        let mut source =
            ChildItemSource::new(arguments(".", &[("recurse", Value::Bool(true))]), &context)
                .unwrap();
        assert!(matches!(
            source.next(&context).unwrap(),
            Some(ChildItemEvent::Value(_))
        ));
        fs::remove_dir(&child).unwrap();
        match std::os::windows::fs::symlink_dir(&fixture.0, &child) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(1314) => {
                eprintln!("owned link fixture requires Developer Mode/privilege: {error}");
                return;
            }
            Err(error) => panic!("cannot create owned link fixture: {error}"),
        }
        let error = source.next(&context).err().unwrap();
        assert!(error.message.contains("reparse-point"), "{error}");
        assert_eq!(
            source.visited, 1,
            "must not enumerate a replacement link or cycle"
        );
    }

    #[cfg(windows)]
    #[test]
    fn recursive_listing_bounds_traversal_even_when_no_files_match() {
        let fixture = Fixture::new();
        fs::create_dir_all(fixture.0.join("child").join("deep")).unwrap();
        fs::write(fixture.0.join("child").join("deep").join("leaf.txt"), b"x").unwrap();
        let mut context = fixture.context();
        let args = arguments(
            ".",
            &[
                ("recurse", Value::Bool(true)),
                ("file", Value::Bool(true)),
                ("filter", Value::String("*.absent".into())),
                ("name", Value::Bool(true)),
            ],
        );
        let command = Command {
            name: "get-childitem".into(),
            arguments: vec![
                Argument::Named("recurse".into(), None),
                Argument::Named("file".into(), None),
                Argument::Named("name".into(), None),
                Argument::Named(
                    "filter".into(),
                    Some(Expr::Literal(Value::String("*.absent".into()))),
                ),
            ],
        };
        context.limits.max_depth = 1;
        assert!(validate(&command, &context)
            .unwrap_err()
            .reason
            .contains("depth"));
        assert!(execute("get-childitem", &args, &[], &mut context)
            .err()
            .unwrap()
            .message
            .contains("depth"));
        context.limits.max_depth = 64;
        context.limits.max_values = 1;
        assert!(validate(&command, &context)
            .unwrap_err()
            .reason
            .contains("count"));
        assert!(execute("get-childitem", &args, &[], &mut context)
            .err()
            .unwrap()
            .message
            .contains("count"));
        context.limits.max_values = 100;
        context.limits.max_output_bytes = 128;
        assert!(validate(&command, &context).is_err());
        assert!(execute("get-childitem", &args, &[], &mut context).is_err());
        context.limits.max_output_bytes = 1024 * 1024;
        validate(&command, &context).unwrap();
        assert!(execute("get-childitem", &args, &[], &mut context)
            .unwrap()
            .values
            .is_empty());
        context
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(validate(&command, &context).is_err());
        assert!(execute("get-childitem", &args, &[], &mut context).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn pattern_expansion_is_bounded_even_when_no_results_match() {
        let fixture = Fixture::new();
        for directory in ["child-a", "child-b"] {
            fs::create_dir(fixture.0.join(directory)).unwrap();
            fs::write(fixture.0.join(directory).join("a.txt"), b"x").unwrap();
        }
        let mut context = fixture.context();
        let args = arguments("child-*\\*.absent", &[("name", Value::Bool(true))]);
        context.limits.max_steps = 1;
        assert!(execute("get-childitem", &args, &[], &mut context)
            .err()
            .unwrap()
            .message
            .contains("limit"));
        context.limits.max_steps = 10000;
        context.limits.max_output_bytes = 8192;
        assert!(execute("get-childitem", &args, &[], &mut context)
            .err()
            .unwrap()
            .message
            .contains("byte"));
        context.limits.max_output_bytes = 1024 * 1024;
        context.limits.max_depth = 0;
        assert!(execute("get-childitem", &args, &[], &mut context)
            .err()
            .unwrap()
            .message
            .contains("depth"));
        context.limits.max_depth = 64;
        context.limits.max_steps = 100;
        assert!(execute("get-childitem", &args, &[], &mut context)
            .err()
            .unwrap()
            .message
            .contains("pattern step"));
        context.limits.max_steps = 10000;
        assert!(execute("get-childitem", &args, &[], &mut context)
            .unwrap()
            .values
            .is_empty());
        context
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(execute("get-childitem", &args, &[], &mut context).is_err());
    }

    #[test]
    fn file_mutations_and_nonrecursive_remove_do_not_delete_children() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        execute("new-item", &arguments("first", &[]), &[], &mut context).unwrap();
        fs::write(fixture.0.join("first"), b"contents").unwrap();
        let copy = arguments("first", &[("destination", Value::String("second".into()))]);
        assert!(execute("copy-item", &copy, &[], &mut context)
            .unwrap()
            .errors
            .is_empty());
        let rename = arguments("second", &[("newname", Value::String("third".into()))]);
        assert!(execute("rename-item", &rename, &[], &mut context)
            .unwrap()
            .errors
            .is_empty());
        assert_eq!(fs::read(fixture.0.join("third")).unwrap(), b"contents");
        fs::create_dir(fixture.0.join("tree")).unwrap();
        fs::write(fixture.0.join("tree").join("keep"), b"keep").unwrap();
        let output = execute("remove-item", &arguments("tree", &[]), &[], &mut context).unwrap();
        assert_eq!(output.errors.len(), 1);
        assert!(fixture.0.join("tree").join("keep").exists());
        let output = execute(
            "remove-item",
            &arguments("tree", &[("recurse", Value::Bool(true))]),
            &[],
            &mut context,
        )
        .unwrap();
        assert!(output.errors.is_empty());
        assert!(!fixture.0.join("tree").exists());
        assert!(fixture.0.join("first").exists());
    }

    #[test]
    fn copying_overwrites_regular_files_and_rejects_case_aliases() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        fs::write(fixture.0.join("source"), b"new contents").unwrap();
        fs::write(fixture.0.join("destination"), b"old").unwrap();
        let args = arguments(
            "source",
            &[("destination", Value::String("destination".into()))],
        );
        let result = execute("copy-item", &args, &[], &mut context).unwrap();
        assert!(result.errors.is_empty());
        assert_eq!(
            fs::read(fixture.0.join("destination")).unwrap(),
            b"new contents"
        );
        #[cfg(windows)]
        {
            let args = arguments("source", &[("destination", Value::String("SOURCE".into()))]);
            let result = execute("copy-item", &args, &[], &mut context).unwrap();
            assert_eq!(result.errors.len(), 1);
            assert_eq!(fs::read(fixture.0.join("source")).unwrap(), b"new contents");
        }
    }

    #[cfg(windows)]
    #[test]
    fn removal_never_descends_into_directory_links() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("target")).unwrap();
        fs::write(fixture.0.join("target").join("keep"), b"keep").unwrap();
        fs::create_dir(fixture.0.join("tree")).unwrap();
        if let Err(error) = std::os::windows::fs::symlink_dir(
            fixture.0.join("target"),
            fixture.0.join("tree").join("link"),
        ) {
            // Windows without Developer Mode or SeCreateSymbolicLinkPrivilege
            // cannot exercise link fixtures; no subprocess/elevation is used.
            if error.raw_os_error() == Some(1314) {
                eprintln!("directory-link fixture unavailable: {error}");
                return;
            }
            panic!("cannot create directory-link fixture: {error}");
        }
        let mut context = fixture.context();
        if listing_profile(&context).is_ok() {
            let mut command = Command {
                name: "get-childitem".into(),
                arguments: vec![Argument::Positional(Expr::Literal(Value::String(
                    "tree".into(),
                )))],
            };
            validate(&command, &context).unwrap();
            let display = validate_display(&command, &context).unwrap_err();
            assert!(display.reason.contains("link-target"), "{display}");
            command.arguments.push(Argument::Named("name".into(), None));
            validate(&command, &context).unwrap();
            validate_display(&command, &context).unwrap();
            let names = execute(
                "get-childitem",
                &arguments("tree", &[("name", Value::Bool(true))]),
                &[],
                &mut context,
            )
            .unwrap();
            assert_eq!(names.values, vec![Value::String("link".into())]);
        }
        let output = execute(
            "remove-item",
            &arguments("tree", &[("recurse", Value::Bool(true))]),
            &[],
            &mut context,
        )
        .unwrap();
        assert!(output.errors.is_empty(), "{:?}", output.errors);
        assert!(!fixture.0.join("tree").exists());
        assert_eq!(
            fs::read(fixture.0.join("target").join("keep")).unwrap(),
            b"keep"
        );
    }

    #[cfg(windows)]
    #[test]
    fn force_removal_handles_hidden_readonly_system_attributes() {
        use std::os::windows::fs::MetadataExt;
        let fixture = Fixture::new();
        let path = fixture.0.join("protected");
        fs::write(&path, b"keep").unwrap();
        let attributes = fs::metadata(&path).unwrap().file_attributes();
        set_attributes(&path, attributes | 1 | 2 | 4).unwrap();
        let mut context = fixture.context();
        let refused = execute(
            "remove-item",
            &arguments("protected", &[]),
            &[],
            &mut context,
        )
        .unwrap();
        let forced = execute(
            "remove-item",
            &arguments("protected", &[("force", Value::Bool(true))]),
            &[],
            &mut context,
        )
        .unwrap();
        if path.exists() {
            set_attributes(&path, attributes).unwrap();
        }
        assert_eq!(refused.errors.len(), 1);
        assert!(forced.errors.is_empty(), "{:?}", forced.errors);
        assert!(!path.exists());
    }

    #[test]
    fn cancellation_and_removal_depth_fail_before_mutation() {
        let fixture = Fixture::new();
        fs::create_dir(fixture.0.join("tree")).unwrap();
        fs::write(fixture.0.join("tree").join("keep"), b"keep").unwrap();
        let mut context = fixture.context();
        context.limits.max_depth = 0;
        let args = arguments("tree", &[("recurse", Value::Bool(true))]);
        assert!(execute("remove-item", &args, &[], &mut context).is_err());
        assert!(fixture.0.join("tree").join("keep").exists());
        context.cancelled.store(true, Ordering::Relaxed);
        assert!(execute(
            "new-item",
            &arguments("not-created", &[]),
            &[],
            &mut context
        )
        .is_err());
        assert!(!fixture.0.join("not-created").exists());
    }
}
