// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Executes the admitted subset without fallback or replay. Compatible transform
//! tails pull filesystem objects/Get-Content lines on demand or traverse a bounded source batch,
//! delivering one object's bounded output before requesting the next object.
//! Host messages bypass pending object-table formatting without becoming data.
//! Resource budgets count cumulative work, including intermediate object copies.
//! Filesystem streaming releases drained per-input byte reservations while
//! retaining charges for callback-owned state and all cumulative work/output.
//! Numeric aggregation uses bounded finite Double statistics; display is delegated to the
//! per-invocation formatter without changing internal pipeline values.

use crate::model::*;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::BTreeMap;

pub fn spec(name: &str) -> Option<CommandSpec> {
    use ParameterKind::{Switch, Value};
    let (parameters, max_positionals): (&'static [(&'static str, ParameterKind)], usize) =
        match name {
            "clear-host" => (&[], 0),
            "write-host" => (
                &[
                    ("object", Value),
                    ("nonewline", Switch),
                    ("separator", Value),
                ],
                usize::MAX,
            ),
            "write-warning" => (&[("message", Value)], 1),
            "write-output" => (
                &[("inputobject", Value), ("noenumerate", Switch)],
                usize::MAX,
            ),
            "where-object" => (
                &[
                    ("filterscript", Value),
                    ("inputobject", Value),
                    ("not", Switch),
                    ("match", Switch),
                    ("notmatch", Switch),
                    ("cmatch", Switch),
                    ("cnotmatch", Switch),
                    ("is", Switch),
                    ("isnot", Switch),
                    ("property", Value),
                    ("value", Value),
                    ("contains", Switch),
                    ("notcontains", Switch),
                    ("in", Switch),
                    ("notin", Switch),
                    ("ccontains", Switch),
                    ("cnotcontains", Switch),
                    ("cin", Switch),
                    ("cnotin", Switch),
                    ("like", Switch),
                    ("notlike", Switch),
                    ("clike", Switch),
                    ("cnotlike", Switch),
                    ("eq", Switch),
                    ("ne", Switch),
                    ("gt", Switch),
                    ("ge", Switch),
                    ("lt", Switch),
                    ("le", Switch),
                    ("ceq", Switch),
                    ("cne", Switch),
                    ("cgt", Switch),
                    ("cge", Switch),
                    ("clt", Switch),
                    ("cle", Switch),
                ],
                2,
            ),
            "foreach-object" => (&[("process", Value)], 1),
            "select-object" => (
                &[
                    ("property", Value),
                    ("expandproperty", Value),
                    ("first", Value),
                    ("inputobject", Value),
                ],
                1,
            ),
            "sort-object" => (
                &[
                    ("property", Value),
                    ("stable", Switch),
                    ("descending", Switch),
                    ("unique", Switch),
                    ("inputobject", Value),
                ],
                1,
            ),
            "measure-object" => (
                &[
                    ("property", Value),
                    ("sum", Switch),
                    ("minimum", Switch),
                    ("maximum", Switch),
                    ("average", Switch),
                    ("standarddeviation", Switch),
                    ("allstats", Switch),
                    ("inputobject", Value),
                ],
                1,
            ),
            "write-error" => (&[("message", Value), ("erroraction", Value)], 1),
            _ => return None,
        };
    Some(CommandSpec {
        parameters,
        max_positionals,
    })
}

// Binding these arguments cannot observe mutations made by another callback.
// Other tails retain the bounded batch path, not a second execution attempt.
pub(crate) fn has_streaming_tail(pipeline: &Pipeline) -> bool {
    has_streaming_stages(&pipeline.stages)
}

pub(crate) fn has_streaming_stages(stages: &[Stage]) -> bool {
    fn fixed(expression: &Expr) -> bool {
        match expression {
            Expr::Literal(_) | Expr::Block(_) => true,
            Expr::Array(values) => values.iter().all(fixed),
            _ => false,
        }
    }
    stages.len() > 1
        && stages[1..].iter().all(|stage| {
            matches!(stage, Stage::Command(command)
            if matches!(crate::intrinsics::canonical(&command.name).as_str(),
                "where-object" | "foreach-object" | "select-object")
            && command.arguments.iter().all(|argument| match argument {
                Argument::Positional(expr) | Argument::Named(_, Some(expr)) => fixed(expr),
                Argument::Named(_, None) => true,
            }))
        })
}

pub(crate) fn is_native(command: &Command) -> bool {
    let name = crate::intrinsics::canonical(&command.name);
    spec(&name).is_none() && crate::intrinsics::spec(&name).is_none()
}

pub(crate) fn native_spans(pipeline: &Pipeline) -> Vec<std::ops::Range<usize>> {
    let mut spans: Vec<std::ops::Range<usize>> = Vec::new();
    for (index, stage) in pipeline.stages.iter().enumerate() {
        if matches!(stage,Stage::Command(command) if is_native(command)) {
            match spans.last_mut() {
                Some(span) if span.end == index => span.end += 1,
                _ => spans.push(index..index + 1),
            }
        }
    }
    spans
}

pub fn execute(
    script: &Script,
    context: &mut Context,
    output: &mut dyn Output,
) -> Result<Completion, EngineError> {
    execute_stateful(script, context, output, &mut ExecutionState::default())
        .map(|(completion, _)| completion)
}

pub(crate) struct ExecutionState {
    pub(crate) locals: BTreeMap<String, Value>,
    pub(crate) success: bool,
    pub(crate) last_exit: Option<i32>,
}

impl Default for ExecutionState {
    fn default() -> Self {
        Self {
            locals: BTreeMap::new(),
            success: true,
            last_exit: None,
        }
    }
}

pub(crate) fn execute_stateful(
    script: &Script,
    context: &mut Context,
    output: &mut dyn Output,
    state: &mut ExecutionState,
) -> Result<(Completion, bool), EngineError> {
    let maximum = context.limits.max_output_bytes;
    let mut output = LimitedOutput {
        output,
        bytes: 0,
        maximum,
        failure: None,
    };
    let output_session = crate::formatter::OutputSession::new(context);
    let mut evaluator = Evaluator {
        context,
        output: &mut output,
        output_session,
        locals: std::mem::take(&mut state.locals),
        success: state.success,
        last_exit: state.last_exit,
        steps: 0,
        depth: 0,
        block_depth: 0,
        values: 0,
        value_bytes: 0,
        retained_revision: 0,
    };
    let result = (|| {
        let retained = evaluator.locals.iter().try_fold(
            (0usize, 0usize),
            |(count, bytes), (name, value)| {
                let (next_count, next_bytes) = size(value, evaluator.context.limits.max_depth)?;
                Ok::<_, EngineError>((
                    count
                        .checked_add(next_count)
                        .ok_or_else(|| EngineError::new("session value limit exceeded"))?,
                    bytes
                        .checked_add(next_bytes)
                        .and_then(|bytes| bytes.checked_add(name.len()))
                        .ok_or_else(|| EngineError::new("session byte limit exceeded"))?,
                ))
            },
        )?;
        evaluator.reserve(retained.0, retained.1)?;
        evaluator.script(script, false)
    })();
    let finished = evaluator.flush_output();
    state.locals = std::mem::take(&mut evaluator.locals);
    state.last_exit = evaluator.last_exit;
    state.success = result.is_ok() && finished.is_ok() && evaluator.success;
    let result = match result {
        Ok(result) => result,
        Err(failure) => {
            if let Err(cleanup) = crate::native_api::cancel_running(evaluator.context) {
                return Err(EngineError::new(format!(
                    "{failure}; process cleanup failed: {cleanup}"
                )));
            }
            return Err(failure);
        }
    };
    if let Err(failure) = finished {
        if let Err(cleanup) = crate::native_api::cancel_running(evaluator.context) {
            return Err(EngineError::new(format!(
                "{failure}; process cleanup failed: {cleanup}"
            )));
        }
        return Err(failure);
    }
    if let Flow::Stop(message) = &result.flow {
        // ActionPreferenceStop is reported by the host after unwinding the
        // invocation, outside that command's redirection destinations.
        evaluator.host_errors(std::slice::from_ref(message))?;
    }
    if matches!(result.flow, Flow::Stop(_) | Flow::Exit(_)) {
        crate::native_api::cancel_running(evaluator.context)?;
    }
    let success = match result.flow {
        Flow::Exit(code) => code == 0,
        Flow::Stop(_) => false,
        _ => evaluator.success,
    };
    let exited = matches!(result.flow, Flow::Exit(_));
    state.success = success;
    Ok((
        Completion {
            exit_code: match result.flow {
                Flow::Exit(code) => code,
                _ => {
                    if evaluator.success {
                        0
                    } else {
                        1
                    }
                }
            },
            success,
        },
        exited,
    ))
}

struct LimitedOutput<'a> {
    output: &'a mut dyn Output,
    bytes: usize,
    maximum: usize,
    failure: Option<EngineError>,
}

impl Output for LimitedOutput<'_> {
    fn write_streamed(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = if bytes.len() <= self.maximum {
            self.output.write_streamed(stream, bytes)
        } else {
            Err(EngineError::new("output chunk byte limit exceeded"))
        };
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn write_host(&mut self, bytes: &[u8]) -> Result<(), EngineError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = match self.bytes.checked_add(bytes.len()) {
            Some(count) if count <= self.maximum => {
                self.bytes = count;
                self.output.write_host(bytes)
            }
            _ => Err(EngineError::new("output byte limit exceeded")),
        };
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn clear_host(&mut self) -> Result<(), EngineError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = self.output.clear_host();
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }

    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        if let Some(error) = &self.failure {
            return Err(error.clone());
        }
        let result = match self.bytes.checked_add(bytes.len()) {
            Some(count) if count <= self.maximum => {
                self.bytes = count;
                self.output.write(stream, bytes)
            }
            _ => Err(EngineError::new("output byte limit exceeded")),
        };
        if let Err(error) = &result {
            self.failure = Some(error.clone());
        }
        result
    }
}

#[derive(Default)]
enum Flow {
    #[default]
    Next,
    Return,
    Break,
    Continue,
    Stop(NativeErrorRecord),
    Exit(i32),
}

#[derive(Default)]
struct Run {
    values: Vec<Value>,
    errors: Vec<NativeErrorRecord>,
    flow: Flow,
}

enum StreamSource {
    Buffered(Run),
    Lines(crate::intrinsics::content::LineSource),
    Native(crate::process::pipeline::NativeLines),
    FileSystem(crate::intrinsics::filesystem::ChildItemSource),
}

struct Evaluator<'a> {
    context: &'a mut Context,
    output: &'a mut dyn Output,
    output_session: crate::formatter::OutputSession,
    locals: BTreeMap<String, Value>,
    success: bool,
    last_exit: Option<i32>,
    steps: usize,
    depth: usize,
    block_depth: usize,
    values: usize,
    value_bytes: usize,
    retained_revision: u64,
}

impl Evaluator<'_> {
    fn stop_errors(&self) -> bool {
        matches!(self.locals.get("erroractionpreference"), Some(Value::String(action)) if action.eq_ignore_ascii_case("Stop"))
    }

    fn flush_output(&mut self) -> Result<(), EngineError> {
        self.context.check_cancelled()?;
        self.output_session.finish(self.output)
    }

    fn host_errors(&mut self, errors: &[NativeErrorRecord]) -> Result<(), EngineError> {
        let mut sink = crate::sinks::prepare(&[], self.context)?;
        sink.write_structured_output(&[], errors, &mut self.output_session, self.output)
    }

    fn account_error(&mut self, error: &NativeErrorRecord) -> Result<(), EngineError> {
        let bytes = std::mem::size_of::<Value>()
            .checked_add(error.heap_bytes())
            .ok_or_else(|| EngineError::new("error record size overflow"))?;
        self.reserve(1, bytes)
    }

    fn error_record(
        &mut self,
        command: &str,
        message: String,
        host_terminating: bool,
    ) -> Result<NativeErrorRecord, EngineError> {
        let bytes = std::mem::size_of::<Value>()
            .checked_add(command.len())
            .and_then(|bytes| bytes.checked_add(message.len()))
            .ok_or_else(|| EngineError::new("error record size overflow"))?;
        self.reserve(1, bytes)?;
        Ok(NativeErrorRecord {
            command: command.into(),
            message,
            host_terminating,
        })
    }

    fn step(&mut self) -> Result<(), EngineError> {
        self.context.check_cancelled()?;
        self.steps = self
            .steps
            .checked_add(1)
            .filter(|steps| *steps <= self.context.limits.max_steps)
            .ok_or_else(|| EngineError::new("execution step limit exceeded"))?;
        Ok(())
    }

    fn enter(&mut self) -> Result<(), EngineError> {
        self.step()?;
        self.depth = self
            .depth
            .checked_add(1)
            .filter(|depth| *depth <= self.context.limits.max_depth)
            .ok_or_else(|| EngineError::new("execution depth limit exceeded"))?;
        Ok(())
    }

    fn account(&mut self, value: &Value) -> Result<(), EngineError> {
        let (count, bytes) = size(value, self.context.limits.max_depth)?;
        self.reserve(count, bytes)
    }

    fn stream_retained_size(&self) -> Result<(usize, usize), EngineError> {
        let mut count = 0usize;
        let mut bytes = 0usize;
        for (name, value) in &self.locals {
            let (values, retained) = size(value, self.context.limits.max_depth)?;
            count = count
                .checked_add(values)
                .ok_or_else(|| EngineError::new("stream retained value size overflow"))?;
            bytes = bytes
                .checked_add(name.len())
                .and_then(|bytes| bytes.checked_add(retained))
                .ok_or_else(|| EngineError::new("stream retained byte size overflow"))?;
        }
        for (name, value) in &self.context.environment {
            count = count
                .checked_add(1)
                .ok_or_else(|| EngineError::new("stream retained environment count overflow"))?;
            bytes = name
                .len()
                .checked_add(value.len())
                .and_then(|length| length.checked_mul(4))
                .and_then(|length| bytes.checked_add(length))
                .ok_or_else(|| EngineError::new("stream environment byte size overflow"))?;
        }
        Ok((count, bytes))
    }

    fn retained_state_changed(&mut self) -> Result<(), EngineError> {
        self.retained_revision = self
            .retained_revision
            .checked_add(1)
            .ok_or_else(|| EngineError::new("retained-state revision limit exceeded"))?;
        Ok(())
    }

    fn reserve(&mut self, count: usize, bytes: usize) -> Result<(), EngineError> {
        self.values = self
            .values
            .checked_add(count)
            .filter(|count| *count <= self.context.limits.max_values)
            .ok_or_else(|| EngineError::new("value limit exceeded"))?;
        self.value_bytes = self
            .value_bytes
            .checked_add(bytes)
            .filter(|bytes| *bytes <= self.context.limits.max_output_bytes)
            .ok_or_else(|| EngineError::new("buffer byte limit exceeded"))?;
        Ok(())
    }

    fn clone_value(&mut self, value: &Value) -> Result<Value, EngineError> {
        self.account(value)?;
        Ok(value.clone())
    }

    fn clone_values(&mut self, values: &[Value]) -> Result<Vec<Value>, EngineError> {
        values.iter().map(|value| self.clone_value(value)).collect()
    }

    fn property(&mut self, value: &Value, name: &str) -> Result<Value, EngineError> {
        if crate::native_api::kind(value).is_some() {
            return crate::native_api::member(value, name, self.context);
        }
        if let Some(property) = value.property(name) {
            self.clone_value(property)
        } else if let Value::Array(values) = value {
            if let Some(property) = crate::intrinsics::json::adapted_scalar_property(value, name) {
                return Ok(property);
            }
            if matches!(name.to_ascii_lowercase().as_str(), "count" | "length") {
                return member(value, name);
            }
            let mut output = Vec::new();
            for value in values {
                self.step()?;
                match self.property(value, name)? {
                    Value::Array(values) => output.extend(values),
                    value => output.push(value),
                }
            }
            Ok(Value::Array(output))
        } else {
            member(value, name)
        }
    }

    fn adapted_property(
        &mut self,
        value: &Value,
        name: &str,
    ) -> Result<Option<Value>, EngineError> {
        if crate::native_api::kind(value).is_some() {
            return crate::native_api::member(value, name, self.context).map(Some);
        }
        // Cmdlets inspect adapted properties, not the language's synthetic
        // singleton Count/Length members.
        if let Some(property) = value.property(name) {
            return self.clone_value(property).map(Some);
        }
        if let Some(property) = crate::intrinsics::json::adapted_scalar_property(value, name) {
            return Ok(Some(property));
        }
        let actual = matches!(
            (value, name.to_ascii_lowercase().as_str()),
            (Value::Array(_), "count" | "length")
                | (Value::String(_), "length")
                | (Value::Record(_), "count")
        ) || matches!((value, name.to_ascii_lowercase().as_str()),
            (Value::Object(object), "count") if object.kind == ObjectKind::OrderedHashtable);
        if actual {
            self.property(value, name).map(Some)
        } else {
            Ok(None)
        }
    }

    fn properties(&mut self, args: &BoundArgs) -> Result<Vec<String>, EngineError> {
        if let Some(value) = args.get("property").or_else(|| args.positional.first()) {
            self.account(value)?;
        }
        property_names(args)
    }

    fn test_membership(
        &mut self,
        left: &Value,
        operator: BinaryOp,
        right: &Value,
    ) -> Result<bool, EngineError> {
        let collection = if matches!(
            operator,
            BinaryOp::In | BinaryOp::NotIn | BinaryOp::CIn | BinaryOp::CNotIn
        ) {
            right
        } else {
            left
        };
        let comparisons = match collection {
            Value::Array(values) => values.len(),
            Value::NoOutput => 0,
            _ => 1,
        };
        self.steps = self
            .steps
            .checked_add(comparisons)
            .filter(|steps| *steps <= self.context.limits.max_steps)
            .ok_or_else(|| EngineError::new("membership step limit exceeded"))?;
        self.context.check_cancelled()?;
        membership(left, operator, right)
    }

    fn test_comparison(
        &mut self,
        left: &Value,
        operator: BinaryOp,
        right: &Value,
    ) -> Result<Value, EngineError> {
        let comparisons = match left {
            Value::Array(values) => values.len(),
            _ => 1,
        };
        self.steps = self
            .steps
            .checked_add(comparisons)
            .filter(|steps| *steps <= self.context.limits.max_steps)
            .ok_or_else(|| EngineError::new("comparison step limit exceeded"))?;
        if matches!(left, Value::Array(_)) {
            self.account(left)?;
        }
        self.context.check_cancelled()?;
        comparison_operator(left, operator, right)
    }

    fn test_wildcard(
        &mut self,
        left: &Value,
        operator: BinaryOp,
        pattern: &Value,
    ) -> Result<Value, EngineError> {
        let (_, source_bytes) = size(left, self.context.limits.max_depth)?;
        let pattern_text = ps_string(pattern)?;
        let pattern_units = pattern_text.encode_utf16().count();
        let work = source_bytes
            .checked_mul(pattern_units.max(1))
            .ok_or_else(|| EngineError::new("wildcard step limit exceeded"))?;
        self.steps = self
            .steps
            .checked_add(work)
            .filter(|steps| *steps <= self.context.limits.max_steps)
            .ok_or_else(|| EngineError::new("wildcard step limit exceeded"))?;
        let pattern_bytes = pattern_units
            .checked_mul(std::mem::size_of::<GlobToken>() + 4)
            .and_then(|bytes| {
                bytes.checked_add(if pattern_text.contains('[') {
                    131_072
                } else {
                    0
                })
            })
            .ok_or_else(|| EngineError::new("wildcard buffer limit exceeded"))?;
        self.reserve(
            0,
            source_bytes
                .checked_mul(4)
                .and_then(|bytes| bytes.checked_add(pattern_bytes))
                .ok_or_else(|| EngineError::new("wildcard buffer limit exceeded"))?,
        )?;
        self.context.check_cancelled()?;
        wildcard(left, operator, pattern)
    }

    fn test_regex(
        &mut self,
        left: &Value,
        operator: BinaryOp,
        pattern: &Value,
    ) -> Result<Value, EngineError> {
        let (_, bytes) = size(left, self.context.limits.max_depth)?;
        let work = bytes
            .checked_mul(pattern.text()?.len().max(1))
            .ok_or_else(|| EngineError::new("regex step limit exceeded"))?;
        self.steps = self
            .steps
            .checked_add(work)
            .filter(|steps| *steps <= self.context.limits.max_steps)
            .ok_or_else(|| EngineError::new("regex step limit exceeded"))?;
        self.context.check_cancelled()?;
        let (value, captures) = crate::operators::regex(left, operator, pattern)?;
        self.account(&value)?;
        if let Some(captures) = captures {
            self.assign(&Variable::Local("matches".into()), captures)?;
        }
        Ok(value)
    }

    fn where_property(
        &mut self,
        args: &BoundArgs,
        input: &[Value],
    ) -> Result<CommandOutput, EngineError> {
        for value in args.positional.iter().chain(args.named.values()) {
            self.account(value)?;
        }
        let (property, operator, needle) = where_membership_filter(args)?;
        let mut result = CommandOutput::default();
        for item in input {
            self.step()?;
            let value = self
                .adapted_property(item, &property)?
                .unwrap_or(Value::Null);
            let matches = if where_presence(args) {
                truth(&value) != args.flag("not")
            } else if crate::operators::is_regex(operator) {
                truth(&self.test_regex(&value, operator, &needle)?)
            } else if matches!(operator, BinaryOp::Is | BinaryOp::IsNot) {
                truth(&crate::operators::type_test(&value, operator, &needle)?)
            } else if matches!(
                operator,
                BinaryOp::Like | BinaryOp::NotLike | BinaryOp::CLike | BinaryOp::CNotLike
            ) {
                truth(&self.test_wildcard(&value, operator, &needle)?)
            } else if matches!(
                operator,
                BinaryOp::Contains
                    | BinaryOp::NotContains
                    | BinaryOp::In
                    | BinaryOp::NotIn
                    | BinaryOp::CContains
                    | BinaryOp::CNotContains
                    | BinaryOp::CIn
                    | BinaryOp::CNotIn
            ) {
                self.test_membership(&value, operator, &needle)?
            } else {
                truth(&self.test_comparison(&value, operator, &needle)?)
            };
            if matches {
                result.values.push(self.clone_value(item)?);
            }
        }
        Ok(result)
    }

    fn arithmetic(
        &mut self,
        left: Value,
        operator: BinaryOp,
        right: Value,
    ) -> Result<Value, EngineError> {
        if operator == BinaryOp::Add {
            let (left_count, left_bytes) = size(&left, self.context.limits.max_depth)?;
            let (right_count, right_bytes) = size(&right, self.context.limits.max_depth)?;
            self.reserve(
                left_count
                    .checked_add(right_count)
                    .ok_or_else(|| EngineError::new("value size overflow"))?,
                left_bytes
                    .checked_add(right_bytes)
                    .ok_or_else(|| EngineError::new("buffer byte limit exceeded"))?,
            )?;
        }
        arithmetic(left, operator, right)
    }

    fn script(&mut self, script: &Script, capture: bool) -> Result<Run, EngineError> {
        self.enter()?;
        let result = self.script_inner(script, capture);
        self.depth -= 1;
        result
    }

    fn script_inner(&mut self, script: &Script, capture: bool) -> Result<Run, EngineError> {
        let mut result = Run::default();
        for statement in &script.statements {
            self.step()?;
            let mut run = match statement {
                Statement::SetMember { target, value } => {
                    let Expr::Member(receiver, member) = target else {
                        return Err(EngineError::new("invalid property assignment target"));
                    };
                    let receiver = self.expression(receiver)?;
                    let value = self.expression(value)?;
                    crate::native_api::set_member(&receiver, member, value, self.context)?;
                    self.success = true;
                    Run::default()
                }
                Statement::Function { .. } => {
                    return Err(EngineError::new("unlowered function definition"))
                }
                Statement::Break => Run {
                    flow: Flow::Break,
                    ..Run::default()
                },
                Statement::Continue => Run {
                    flow: Flow::Continue,
                    ..Run::default()
                },
                Statement::Loop {
                    initial,
                    condition,
                    body,
                    repeat,
                    at_least_once,
                    until,
                } => {
                    let mut run = self.script(initial, capture)?;
                    let mut first = true;
                    while matches!(run.flow, Flow::Next) {
                        self.step()?;
                        if !(first && *at_least_once)
                            && truth(&self.expression(condition)?) == *until
                        {
                            break;
                        }
                        first = false;
                        let mut iteration = self.script(body, capture)?;
                        run.values.append(&mut iteration.values);
                        run.errors.append(&mut iteration.errors);
                        match iteration.flow {
                            Flow::Break => break,
                            Flow::Next | Flow::Continue => {}
                            flow => {
                                run.flow = flow;
                                break;
                            }
                        }
                        let mut increment = self.script(repeat, capture)?;
                        run.values.append(&mut increment.values);
                        run.errors.append(&mut increment.errors);
                        if !matches!(increment.flow, Flow::Next) {
                            run.flow = increment.flow;
                        }
                    }
                    run
                }
                Statement::Pipeline(pipeline) => self.pipeline(pipeline, capture)?,
                Statement::Assignment { target, op, value } => {
                    // A direct expression assignment preserves a singleton/empty
                    // array; pipeline capture instead collapses emitted objects.
                    let mut run =
                        if let [Statement::Pipeline(pipeline)] = value.statements.as_slice() {
                            if let ([Stage::Expression(expression)], true) =
                                (pipeline.stages.as_slice(), pipeline.redirections.is_empty())
                            {
                                let value = self.expression(expression)?;
                                if *op != AssignOp::Bind {
                                    self.success = true;
                                }
                                Run {
                                    values: vec![value],
                                    ..Run::default()
                                }
                            } else {
                                self.script(value, true)?
                            }
                        } else {
                            self.script(value, true)?
                        };
                    if matches!(run.flow, Flow::Next | Flow::Return) {
                        let rhs = collapse(std::mem::take(&mut run.values));
                        let value = match op {
                            AssignOp::Set | AssignOp::Bind => rhs,
                            AssignOp::Add => {
                                let left = self.variable(target)?;
                                self.arithmetic(left, BinaryOp::Add, rhs)?
                            }
                            AssignOp::Subtract => {
                                let left = self.variable(target)?;
                                self.arithmetic(left, BinaryOp::Subtract, rhs)?
                            }
                        };
                        self.assign(target, value)?;
                        run.flow = Flow::Next;
                    }
                    run
                }
                Statement::If {
                    branches,
                    otherwise,
                } => {
                    let mut selected = otherwise;
                    for (condition, branch) in branches {
                        if truth(&self.expression(condition)?) {
                            selected = branch;
                            break;
                        }
                    }
                    self.script(selected, capture)?
                }
                Statement::Foreach {
                    variable,
                    iterable,
                    body,
                } => {
                    let iterable = self.expression(iterable)?;
                    let mut run = Run::default();
                    for item in if matches!(iterable, Value::Null) {
                        Vec::new()
                    } else {
                        enumerate(iterable)
                    } {
                        self.step()?;
                        self.reserve(0, variable.len())?;
                        self.assign(&Variable::Local(variable.clone()), item)?;
                        let mut iteration = self.script(body, capture)?;
                        run.values.append(&mut iteration.values);
                        run.errors.append(&mut iteration.errors);
                        match iteration.flow {
                            Flow::Break => break,
                            Flow::Next | Flow::Continue => {}
                            flow => {
                                run.flow = flow;
                                break;
                            }
                        }
                    }
                    run
                }
                Statement::Return(pipeline) => {
                    let mut run = if let Some(pipeline) = pipeline {
                        self.pipeline(pipeline, capture)?
                    } else {
                        Run::default()
                    };
                    if matches!(run.flow, Flow::Next) {
                        run.flow = Flow::Return;
                    }
                    run
                }
                Statement::Exit(expression) => {
                    let code = match expression {
                        None => 0,
                        Some(expression) => integer(&self.expression(expression)?)?
                            .try_into()
                            .map_err(|_| EngineError::new("exit code is outside Int32"))?,
                    };
                    Run {
                        flow: Flow::Exit(code),
                        ..Run::default()
                    }
                }
            };
            if !capture && !run.errors.is_empty() {
                self.host_errors(&run.errors)?;
                run.errors.clear();
            }
            result.values.append(&mut run.values);
            result.errors.append(&mut run.errors);
            if !matches!(run.flow, Flow::Next) {
                result.flow = run.flow;
                break;
            }
        }
        Ok(result)
    }

    fn variable(&mut self, variable: &Variable) -> Result<Value, EngineError> {
        let name = match variable {
            Variable::Env(name) | Variable::Local(name) => name,
        };
        self.reserve(0, name.len())?;
        let variable_size = match variable {
            Variable::Env(name) => self
                .context
                .env(name)
                .map(|value| {
                    value
                        .to_str()
                        .map(|text| (1, text.len()))
                        .ok_or_else(|| EngineError::new("environment value is not Unicode"))
                })
                .transpose()?,
            Variable::Local(name) => {
                let name = name.to_ascii_lowercase();
                let name = if name == "psitem" { "_" } else { &name };
                self.locals
                    .get(name)
                    .map(|value| size(value, self.context.limits.max_depth))
                    .transpose()?
            }
        };
        if let Some((count, bytes)) = variable_size {
            self.reserve(count, bytes)?;
        }
        match variable {
            Variable::Env(name) => self
                .context
                .env(name)
                .map(|value| {
                    value
                        .to_str()
                        .map(|value| Value::String(value.to_owned()))
                        .ok_or_else(|| EngineError::new("environment value is not Unicode"))
                })
                .unwrap_or(Ok(Value::Null)),
            Variable::Local(name) => {
                let name = name.to_ascii_lowercase();
                Ok(match name.as_str() {
                    name if crate::native_api::automatic_type(name).is_some() => {
                        crate::native_api::automatic(name)
                            .ok_or_else(|| EngineError::new("native identity unavailable"))?
                    }
                    "erroractionpreference" => self
                        .locals
                        .get(&name)
                        .cloned()
                        .unwrap_or(Value::String("Continue".into())),
                    "true" => Value::Bool(true),
                    "false" => Value::Bool(false),
                    "null" => Value::Null,
                    "?" => Value::Bool(self.success),
                    "pwd" => crate::intrinsics::filesystem::current_location(self.context)?,
                    "lastexitcode" => {
                        self.locals.get("lastexitcode").cloned().unwrap_or_else(|| {
                            self.last_exit.map(Value::Int32).unwrap_or(Value::Null)
                        })
                    }
                    "psitem" => self.locals.get("_").cloned().unwrap_or(Value::Null),
                    _ => self.locals.get(&name).cloned().unwrap_or(Value::Null),
                })
            }
        }
    }

    fn assign(&mut self, variable: &Variable, value: Value) -> Result<(), EngineError> {
        self.account(&value)?;
        let name = match variable {
            Variable::Env(name) | Variable::Local(name) => name,
        };
        self.reserve(0, name.len())?;
        self.retained_state_changed()?;
        match variable {
            Variable::Env(name) => {
                if name.is_empty() || name.contains(['=', '\0']) {
                    return Err(EngineError::new("invalid environment variable name"));
                }
                let text = if matches!(value, Value::Null | Value::NoOutput) {
                    None
                } else {
                    Some(value.text()?)
                };
                if text.as_ref().is_some_and(|text| text.contains('\0')) {
                    return Err(EngineError::new("environment variable contains NUL"));
                }
                self.context.set_env(name, text.map(Into::into));
            }
            Variable::Local(name) => {
                let name = name.to_ascii_lowercase();
                if matches!(name.as_str(), "true" | "false" | "null" | "?" | "pwd")
                    || crate::native_api::automatic_type(&name).is_some()
                {
                    return Err(EngineError::new(
                        "cannot assign a read-only automatic variable",
                    ));
                }
                if name == "lastexitcode" {
                    let code = if matches!(value, Value::Null) {
                        None
                    } else {
                        Some(
                            integer(&value)?
                                .try_into()
                                .map_err(|_| EngineError::new("LASTEXITCODE is outside Int32"))?,
                        )
                    };
                    if self.block_depth == 0 {
                        self.last_exit = code;
                    } else {
                        self.locals
                            .insert(name, code.map(Value::Int32).unwrap_or(Value::Null));
                    }
                } else {
                    self.locals
                        .insert(if name == "psitem" { "_".into() } else { name }, value);
                }
            }
        }
        Ok(())
    }

    fn expression(&mut self, expression: &Expr) -> Result<Value, EngineError> {
        self.enter()?;
        let result = self.expression_inner(expression);
        self.depth -= 1;
        let value = result?;
        self.account(&value)?;
        Ok(value)
    }

    fn expression_inner(&mut self, expression: &Expr) -> Result<Value, EngineError> {
        match expression {
            Expr::StaticMember(ty, name) => {
                crate::native_api::static_property(ty, name, self.context)
            }
            Expr::Call(target, arguments) => {
                let arguments = arguments
                    .iter()
                    .map(|argument| self.expression(argument))
                    .collect::<Result<Vec<_>, _>>()?;
                match target.as_ref() {
                    Expr::StaticMember(ty, name) => {
                        if crate::native_api::console_write_line(ty, name) {
                            let [Value::String(text)] = arguments.as_slice() else {
                                return Err(EngineError::new(
                                    "Console.WriteLine requires one string",
                                ));
                            };
                            let newline = if cfg!(windows) { "\r\n" } else { "\n" };
                            if text.len().saturating_add(newline.len())
                                > self.context.limits.max_output_bytes
                            {
                                return Err(EngineError::new(
                                    "Console.WriteLine output byte limit exceeded",
                                ));
                            }
                            self.output
                                .write_host(format!("{text}{newline}").as_bytes())?;
                            return Ok(Value::NoOutput);
                        }
                        crate::native_api::static_call(ty, name, &arguments, self.context)
                    }
                    Expr::Member(receiver, name) => {
                        let receiver = self.expression(receiver)?;
                        crate::native_api::method(&receiver, name, &arguments, self.context)
                    }
                    _ => Err(EngineError::new("invalid native method target")),
                }
            }
            Expr::Literal(value) => self.clone_value(value),
            Expr::Variable(variable) => self.variable(variable),
            Expr::Array(expressions) => expressions
                .iter()
                .map(|expr| self.expression(expr))
                .collect::<Result<Vec<_>, _>>()
                .map(Value::Array),
            Expr::Hashtable(fields) => {
                let mut record = BTreeMap::new();
                for (key, expression) in fields {
                    if record
                        .keys()
                        .any(|existing: &String| existing.eq_ignore_ascii_case(key))
                    {
                        return Err(EngineError::new("duplicate hashtable key"));
                    }
                    self.reserve(0, key.len())?;
                    let value = self.expression(expression)?;
                    record.insert(
                        key.clone(),
                        if matches!(value, Value::NoOutput) {
                            Value::Null
                        } else {
                            value
                        },
                    );
                }
                Ok(Value::Record(record))
            }
            Expr::Member(expression, name) => {
                let value = self.expression(expression)?;
                if crate::native_api::kind(&value).is_some() {
                    return crate::native_api::member(&value, name, self.context);
                }
                self.property(&value, name)
            }
            Expr::Index(expression, index) => {
                let value = self.expression(expression)?;
                let index = self.expression(index)?;
                match value {
                    Value::Object(ref object) if object.kind == ObjectKind::RegexCaptures => {
                        let value = crate::operators::capture_index(object, &index)?;
                        self.clone_value(&value)
                    }
                    Value::Object(ref object) if object.kind == ObjectKind::OrderedHashtable => {
                        match &index {
                            Value::String(key) => {
                                Ok(object.fields.get(key).cloned().unwrap_or(Value::Null))
                            }
                            _ => Err(EngineError::new(
                                "ordered dictionary indexing requires a string key",
                            )),
                        }
                    }
                    Value::Record(_) => match value.property(&index.text()?) {
                        Some(value) => self.clone_value(value),
                        None => Ok(Value::Null),
                    },
                    Value::Object(_) | Value::ErrorRecord(_) => {
                        let index = integer(&index)?;
                        if matches!(index, 0 | -1) {
                            self.clone_value(&value)
                        } else {
                            Ok(Value::Null)
                        }
                    }
                    Value::Array(values) => {
                        let mut index = integer(&index)?;
                        if index < 0 {
                            index = index
                                .checked_add(
                                    i64::try_from(values.len())
                                        .map_err(|_| EngineError::new("array is too long"))?,
                                )
                                .ok_or_else(|| EngineError::new("index overflow"))?;
                        }
                        match usize::try_from(index)
                            .ok()
                            .and_then(|index| values.get(index))
                        {
                            Some(value) => self.clone_value(value),
                            None => Ok(Value::Null),
                        }
                    }
                    Value::String(text) => {
                        let characters: Vec<_> = text.chars().collect();
                        if text.encode_utf16().count() != characters.len() {
                            return Err(EngineError::new(
                                "indexing supplementary Unicode characters is unsupported",
                            ));
                        }
                        let mut index = integer(&index)?;
                        if index < 0 {
                            index += i64::try_from(characters.len())
                                .map_err(|_| EngineError::new("string is too long"))?;
                        }
                        Ok(usize::try_from(index)
                            .ok()
                            .and_then(|index| characters.get(index))
                            .map(|character| Value::String(character.to_string()))
                            .unwrap_or(Value::Null))
                    }
                    _ => Err(EngineError::new("indexing this value is unsupported")),
                }
            }
            Expr::Unary(operator, expression) => {
                let value = self.expression(expression)?;
                match operator {
                    UnaryOp::Not => Ok(Value::Bool(!truth(&value))),
                    UnaryOp::Negate if matches!(value, Value::UInt64(_)) => {
                        let Value::UInt64(number) = value else {
                            unreachable!()
                        };
                        Ok(Value::Float(-(number as f64)))
                    }
                    UnaryOp::Negate if matches!(value, Value::Int32(_)) => {
                        let Value::Int32(number) = value else {
                            unreachable!()
                        };
                        Ok(number
                            .checked_neg()
                            .map(Value::Int32)
                            .unwrap_or_else(|| Value::Float(-f64::from(number))))
                    }
                    UnaryOp::Negate if matches!(value, Value::Float(number) if number.is_finite()) =>
                    {
                        let Value::Float(number) = value else {
                            unreachable!()
                        };
                        Ok(Value::Float(-number))
                    }
                    UnaryOp::Negate => integer(&value)?
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| EngineError::new("integer overflow")),
                }
            }
            Expr::Binary(left, operator, right) => {
                let left = self.expression(left)?;
                if *operator == BinaryOp::And && !truth(&left) {
                    return Ok(Value::Bool(false));
                }
                if *operator == BinaryOp::Or && truth(&left) {
                    return Ok(Value::Bool(true));
                }
                let right = self.expression(right)?;
                match operator {
                    BinaryOp::Format => {
                        crate::startup::format(&left, &right, self.context.limits.max_output_bytes)
                    }
                    BinaryOp::Match
                    | BinaryOp::NotMatch
                    | BinaryOp::CMatch
                    | BinaryOp::CNotMatch => self.test_regex(&left, *operator, &right),
                    BinaryOp::Is | BinaryOp::IsNot => {
                        crate::operators::type_test(&left, *operator, &right)
                    }
                    BinaryOp::And | BinaryOp::Or => Ok(Value::Bool(truth(&right))),
                    BinaryOp::Add | BinaryOp::Subtract => self.arithmetic(left, *operator, right),
                    BinaryOp::Contains
                    | BinaryOp::NotContains
                    | BinaryOp::In
                    | BinaryOp::NotIn
                    | BinaryOp::CContains
                    | BinaryOp::CNotContains
                    | BinaryOp::CIn
                    | BinaryOp::CNotIn => self
                        .test_membership(&left, *operator, &right)
                        .map(Value::Bool),
                    BinaryOp::Like | BinaryOp::NotLike | BinaryOp::CLike | BinaryOp::CNotLike => {
                        self.test_wildcard(&left, *operator, &right)
                    }
                    _ => self.test_comparison(&left, *operator, &right),
                }
            }
            Expr::Interpolated(parts) => {
                let mut text = String::new();
                for part in parts {
                    let next = match part {
                        StringPart::Text(text) => {
                            self.reserve(0, text.len())?;
                            text.clone()
                        }
                        StringPart::Expression(expression) => {
                            self.expression(expression)?.text()?
                        }
                    };
                    if text
                        .len()
                        .checked_add(next.len())
                        .is_none_or(|len| len > self.context.limits.max_output_bytes)
                    {
                        return Err(EngineError::new("interpolation byte limit exceeded"));
                    }
                    text.push_str(&next);
                }
                Ok(Value::String(text))
            }
            Expr::Subexpression(script) | Expr::Collect(script) => {
                let run = self.script(script, true)?;
                if let Flow::Stop(error) = &run.flow {
                    return Err(EngineError::new(format!(
                        "{}: {}",
                        error.command, error.message
                    )));
                }
                if !matches!(run.flow, Flow::Next | Flow::Return) {
                    return Err(EngineError::new("exit inside an expression is unsupported"));
                }
                if !run.errors.is_empty() {
                    return Err(EngineError::new(
                        "error-producing subexpression is outside the pure expression subset",
                    ));
                }
                Ok(if matches!(expression, Expr::Collect(_)) {
                    Value::Array(run.values)
                } else {
                    collapse(run.values)
                })
            }
            Expr::Block(script) => {
                let (count, bytes) = script_size(script, self.context.limits.max_depth)?;
                self.reserve(count, bytes)?;
                Ok(Value::Block(script.clone()))
            }
        }
    }

    fn bind(&mut self, command: &Command, spec: CommandSpec) -> Result<BoundArgs, EngineError> {
        let mut bound = BoundArgs::default();
        let mut arguments = command.arguments.iter();
        while let Some(argument) = arguments.next() {
            match argument {
                Argument::Positional(expression) => {
                    bound.positional.push(self.expression(expression)?)
                }
                Argument::Named(name, expression) => {
                    let name = name.to_ascii_lowercase();
                    let (_, kind) = spec
                        .parameters
                        .iter()
                        .find(|(parameter, _)| *parameter == name)
                        .ok_or_else(|| EngineError::new(format!("unknown parameter: {name}")))?;
                    let value = match (kind, expression) {
                        (_, Some(expression)) => self.expression(expression)?,
                        (ParameterKind::Switch, None) => Value::Bool(true),
                        (ParameterKind::Value, None) => match arguments.next() {
                            Some(Argument::Positional(expression)) => {
                                self.expression(expression)?
                            }
                            _ => {
                                return Err(EngineError::new(format!(
                                    "missing parameter value: {name}"
                                )))
                            }
                        },
                    };
                    if matches!(kind, ParameterKind::Switch) && !matches!(value, Value::Bool(_)) {
                        return Err(EngineError::new("switch requires a Boolean"));
                    }
                    if bound.named.insert(name, value).is_some() {
                        return Err(EngineError::new("duplicate named parameter"));
                    }
                }
            }
        }
        if bound.positional.len() > spec.max_positionals {
            return Err(EngineError::new("too many positional arguments"));
        }
        crate::intrinsics::filesystem::normalize_arguments(command, &mut bound);
        Ok(bound)
    }

    fn native_commands(
        &mut self,
        stages: &[Stage],
        piped: bool,
    ) -> Result<Vec<crate::process::pipeline::Invocation>, EngineError> {
        let mut commands = Vec::new();
        for stage in stages {
            let Stage::Command(command) = stage else {
                return Err(EngineError::new("invalid native pipeline stage"));
            };
            let mut arguments = Vec::new();
            for argument in &command.arguments {
                match argument {
                    Argument::Positional(expression) => {
                        for value in enumerate(self.expression(expression)?) {
                            arguments.push(value.text()?);
                        }
                    }
                    Argument::Named(name, None) => arguments.push(format!("-{name}")),
                    _ => return Err(EngineError::new("unsupported native pipeline argument")),
                }
            }
            let name = if cfg!(windows)
                && (piped || !commands.is_empty())
                && command.name.eq_ignore_ascii_case("more")
            {
                "more.com".into()
            } else {
                command.name.clone()
            };
            commands.push(crate::process::pipeline::Invocation { name, arguments });
        }
        Ok(commands)
    }

    fn pipeline(&mut self, pipeline: &Pipeline, capture: bool) -> Result<Run, EngineError> {
        if !capture && pipeline.redirections.is_empty() {
            if let Some(span) = native_spans(pipeline).last() {
                let (start, end) = (span.start, span.end);
                if start > 0 && end == pipeline.stages.len() {
                    let commands = self.native_commands(&pipeline.stages[start..end], true)?;
                    self.flush_output()?;
                    let sink = crate::sinks::prepare_native(&commands, self.context)?;
                    let prefix = Pipeline {
                        stages: pipeline.stages[..start].to_vec(),
                        redirections: Vec::new(),
                    };
                    return self.pipeline_to(&prefix, false, Some(sink));
                }
            }
        }
        self.pipeline_to(pipeline, capture, None)
    }

    fn pipeline_to(
        &mut self,
        pipeline: &Pipeline,
        capture: bool,
        sink: Option<crate::sinks::PreparedSink>,
    ) -> Result<Run, EngineError> {
        self.step()?;
        let mut redirects = Vec::new();
        for redirection in &pipeline.redirections {
            let target = match &redirection.target {
                RedirectTarget::Null => ResolvedTarget::Null,
                RedirectTarget::Stream(stream) => ResolvedTarget::Stream(*stream),
                RedirectTarget::File(expression) => {
                    let path = self.expression(expression)?.text()?;
                    if path.is_empty() {
                        return Err(EngineError::new("empty redirection path"));
                    }
                    ResolvedTarget::File(self.context.cwd.join(path))
                }
            };
            redirects.push(ResolvedRedirection {
                stream: redirection.stream,
                append: redirection.append,
                target,
            });
        }
        let mut sink = match sink {
            Some(sink) => sink,
            None => crate::sinks::prepare(&redirects, self.context)?,
        };
        let mut run = Run::default();
        let mut upstream_errors = Vec::new();
        let mut pipeline_success = true;
        for (index, stage) in pipeline.stages.iter().enumerate() {
            self.step()?;
            let mut command_output = match stage {
                Stage::Invoke { .. } => {
                    return Err(EngineError::new("unlowered command invocation"))
                }
                Stage::Expression(expression) if index == 0 => CommandOutput {
                    values: enumerate(self.expression(expression)?),
                    ..CommandOutput::default()
                },
                Stage::Expression(_) => {
                    return Err(EngineError::new(
                        "expression must be the first pipeline stage",
                    ))
                }
                Stage::Block(script) | Stage::ScriptFile { body: script, .. } => {
                    if index != 0 {
                        return Err(EngineError::new(
                            "literal block cannot consume pipeline input",
                        ));
                    }
                    let mut saved_size = (0, 0);
                    for (name, value) in &self.locals {
                        add_size(&mut saved_size, size(value, self.context.limits.max_depth)?)?;
                        add_size(&mut saved_size, (0, name.len()))?;
                    }
                    self.reserve(saved_size.0, saved_size.1)?;
                    let saved = self.locals.clone();
                    if let Stage::ScriptFile { path, .. } = stage {
                        for (name, value) in [
                            ("pscommandpath", path.to_str()),
                            (
                                "psscriptroot",
                                path.parent().and_then(std::path::Path::to_str),
                            ),
                        ] {
                            self.locals.insert(
                                name.into(),
                                Value::String(
                                    value
                                        .ok_or_else(|| EngineError::new("non-Unicode script path"))?
                                        .into(),
                                ),
                            );
                        }
                    }
                    self.block_depth = self
                        .block_depth
                        .checked_add(1)
                        .ok_or_else(|| EngineError::new("execution depth limit exceeded"))?;
                    let child = self.script(script, true);
                    self.block_depth -= 1;
                    self.locals = saved;
                    let mut child = child?;
                    if let Stage::ScriptFile { entry, .. } = stage {
                        if let Flow::Exit(code) = child.flow {
                            self.last_exit = Some(code);
                            self.success = code == 0;
                            pipeline_success &= self.success;
                            if !entry {
                                child.flow = Flow::Next;
                            }
                        }
                    }
                    if matches!(child.flow, Flow::Exit(_) | Flow::Stop(_)) {
                        run.flow = child.flow;
                    }
                    CommandOutput {
                        values: child.values,
                        warnings: Vec::new(),
                        errors: Vec::new(),
                        error_records: child.errors,
                        native_exit: None,
                    }
                }
                Stage::Command(command) => {
                    let name = crate::intrinsics::canonical(&command.name);
                    let command_spec = spec(&name).or_else(|| crate::intrinsics::spec(&name));
                    if let Some(command_spec) = command_spec {
                        let args = self.bind(command, command_spec)?;
                        self.success = true;
                        if index == 0
                            && name == "get-childitem"
                            && !capture
                            && (pipeline.stages.len() == 1 || has_streaming_tail(pipeline))
                            && pipeline.redirections.is_empty()
                            && crate::intrinsics::filesystem::stream_source_eligible(&args)
                        {
                            let source = crate::intrinsics::filesystem::ChildItemSource::new(
                                args,
                                self.context,
                            )?;
                            return self.stream_tail(
                                pipeline,
                                StreamSource::FileSystem(source),
                                sink,
                                capture,
                                true,
                            );
                        }
                        if index == 0
                            && name == "get-content"
                            && !args.flag("raw")
                            && (pipeline.stages.len() == 1 || has_streaming_tail(pipeline))
                        {
                            let source =
                                crate::intrinsics::content::LineSource::new(&args, self.context)?;
                            return self.stream_tail(
                                pipeline,
                                StreamSource::Lines(source),
                                sink,
                                capture,
                                true,
                            );
                        }
                        if spec(&name).is_some() {
                            let (output, flow) = self.transform(&name, &args, &run.values)?;
                            pipeline_success &= self.success;
                            if !matches!(flow, Flow::Next) {
                                run.flow = flow;
                            }
                            output
                        } else {
                            if crate::intrinsics::environment::handles(&args)
                                && crate::intrinsics::environment::mutates(&name)
                            {
                                self.retained_state_changed()?;
                            }
                            let mut result = crate::intrinsics::execute(
                                &name,
                                &args,
                                &run.values,
                                self.context,
                            )?;
                            if matches!(args.get("erroraction"), Some(Value::String(action)) if action.eq_ignore_ascii_case("Stop"))
                            {
                                for error in &mut result.error_records {
                                    error.host_terminating = true;
                                }
                            }
                            result
                        }
                    } else {
                        let end = native_spans(pipeline)
                            .first()
                            .ok_or_else(|| EngineError::new("native pipeline layout unavailable"))?
                            .end;
                        if end - index > 1 || end < pipeline.stages.len() || capture {
                            let mut result = self.native_segment(
                                pipeline,
                                index..end,
                                run,
                                sink,
                                capture,
                                pipeline_success,
                            )?;
                            result.errors.splice(0..0, upstream_errors);
                            return Ok(result);
                        }
                        let mut args = Vec::new();
                        for argument in &command.arguments {
                            match argument {
                                Argument::Positional(expression) => {
                                    for value in enumerate(self.expression(expression)?) {
                                        args.push(value.text()?);
                                    }
                                }
                                Argument::Named(name, None) => args.push(format!("-{name}")),
                                Argument::Named(_, Some(_)) => {
                                    return Err(EngineError::new(
                                        "native named colon arguments are unsupported",
                                    ))
                                }
                            }
                        }
                        self.flush_output()?;
                        let input = if index > 0 {
                            let bytes = crate::formatter::native_input(&run.values, self.context)?;
                            self.reserve(0, bytes.len())?;
                            Some(bytes)
                        } else {
                            None
                        };
                        let mut transport = NativeOutput {
                            sink: &mut sink,
                            output: self.output,
                            bytes: &mut self.value_bytes,
                            maximum: self.context.limits.max_output_bytes,
                        };
                        let code = crate::process::run_native_input(
                            if cfg!(windows)
                                && index > 0
                                && command.name.eq_ignore_ascii_case("more")
                            {
                                "more.com"
                            } else {
                                &command.name
                            },
                            &args,
                            self.context,
                            &mut transport,
                            input.as_deref(),
                            self.context.native_console,
                        )?;
                        self.last_exit = Some(code);
                        self.success = pipeline_success && code == 0;
                        return Ok(run);
                    }
                }
            };
            for warning in &command_output.warnings {
                // Stream-3 redirection is rejected by preflight; host warnings
                // bypass this pipeline's success/error destinations.
                self.context.check_cancelled()?;
                let bytes = crate::formatter::render_warning(warning, &self.context.rendering)?;
                self.output.write_host(&bytes)?;
            }
            for value in &command_output.values {
                self.account(value)?;
            }
            if !command_output.errors.is_empty() {
                let command = match stage {
                    Stage::Command(command) => crate::intrinsics::display_name(&command.name),
                    Stage::Block(_) => "ScriptBlock".into(),
                    Stage::ScriptFile { path, .. } => path.display().to_string(),
                    Stage::Invoke { .. } => "Invocation".into(),
                    Stage::Expression(_) => "Expression".into(),
                };
                for message in std::mem::take(&mut command_output.errors) {
                    command_output
                        .error_records
                        .push(self.error_record(&command, message, false)?);
                }
            }
            for error in &command_output.error_records {
                self.account_error(error)?;
            }
            if self.stop_errors()
                && matches!(stage, Stage::Command(command) if !matches!(
                    crate::intrinsics::canonical(&command.name).as_str(),
                    "write-error" | "where-object" | "foreach-object"
                ))
            {
                for error in &mut command_output.error_records {
                    error.host_terminating = true;
                }
            }
            if let Some(index) = command_output
                .error_records
                .iter()
                .position(|error| error.host_terminating)
            {
                run.flow = Flow::Stop(command_output.error_records.remove(index));
                command_output.error_records.truncate(index);
            }
            let error_status_boundary = match stage {
                Stage::Block(_) | Stage::ScriptFile { .. } => true,
                Stage::Command(command) => matches!(
                    crate::intrinsics::canonical(&command.name).as_str(),
                    "where-object" | "foreach-object"
                ),
                _ => false,
            };
            if !command_output.error_records.is_empty() && !error_status_boundary {
                pipeline_success = false;
            }
            if matches!(run.flow, Flow::Stop(_)) {
                pipeline_success = false;
            }
            if let Stage::Command(command) = stage {
                if crate::intrinsics::canonical(&command.name) == "write-error" {
                    pipeline_success = false;
                }
            }
            if let Some(code) = command_output.native_exit {
                self.last_exit = Some(code);
                pipeline_success = code == 0;
            }
            run.values = std::mem::take(&mut command_output.values);
            if index + 1 < pipeline.stages.len() {
                if capture {
                    upstream_errors.append(&mut command_output.error_records);
                } else {
                    self.host_errors(&command_output.error_records)?;
                }
            } else {
                run.errors.append(&mut command_output.error_records);
            }
            if index == 0 && matches!(run.flow, Flow::Next) && has_streaming_tail(pipeline) {
                run.errors = upstream_errors;
                return self.stream_tail(
                    pipeline,
                    StreamSource::Buffered(run),
                    sink,
                    capture,
                    pipeline_success,
                );
            }
            if !matches!(run.flow, Flow::Next) {
                break;
            }
        }
        self.success = pipeline_success;
        if capture {
            let (values, errors) = sink.collect_output(
                std::mem::take(&mut run.values),
                std::mem::take(&mut run.errors),
                &mut self.output_session,
                self.output,
            )?;
            run.values = values;
            run.errors = upstream_errors;
            run.errors.extend(errors);
        } else {
            sink.write_structured_output(
                &run.values,
                &run.errors,
                &mut self.output_session,
                self.output,
            )?;
            run.values.clear();
            run.errors.clear();
        }
        if let Some(completion) = sink.native_completion() {
            self.last_exit = Some(completion.last_exit);
            self.success &= completion.success;
        }
        Ok(run)
    }

    fn stream_tail(
        &mut self,
        pipeline: &Pipeline,
        source: StreamSource,
        mut sink: crate::sinks::PreparedSink,
        capture: bool,
        success: bool,
    ) -> Result<Run, EngineError> {
        let shell = matches!(&source, StreamSource::FileSystem(_))
            && !capture
            && self.context.shell_filesystem_streaming;
        if shell {
            sink.enable_streaming();
        }
        let previous = self.output_session.set_streaming(shell);
        let result = self.stream_tail_inner(pipeline, source, sink, capture, success);
        self.output_session.set_streaming(previous);
        result
    }

    fn stream_tail_inner(
        &mut self,
        pipeline: &Pipeline,
        source: StreamSource,
        mut sink: crate::sinks::PreparedSink,
        capture: bool,
        mut success: bool,
    ) -> Result<Run, EngineError> {
        let shell = matches!(&source, StreamSource::FileSystem(_))
            && !capture
            && self.context.shell_filesystem_streaming;
        let mut stages = Vec::new();
        for stage in &pipeline.stages[1..] {
            let Stage::Command(command) = stage else {
                return Err(EngineError::new("invalid streaming tail"));
            };
            let name = crate::intrinsics::canonical(&command.name);
            let args = self.bind(command, spec(&name).unwrap())?;
            let first = if name == "select-object" {
                args.get("first").map(integer).transpose()?
            } else {
                None
            };
            if first.is_some_and(|count| count < 0) {
                return Err(EngineError::new("First must be nonnegative"));
            }
            stages.push((name, args, first));
        }
        let mut result = Run::default();
        let mut ephemeral = if matches!(&source, StreamSource::FileSystem(_)) && !capture {
            Some((
                (self.values, self.value_bytes, self.steps),
                self.stream_retained_size()?,
                self.retained_revision,
                (0usize, 0usize),
            ))
        } else {
            None
        };
        let (mut source, mut lines, mut native, mut filesystem) = match source {
            StreamSource::Buffered(source) => (source, None, None, None),
            StreamSource::Lines(lines) => (Run::default(), Some(lines), None, None),
            StreamSource::Native(native) => (Run::default(), None, Some(native), None),
            StreamSource::FileSystem(source) => (Run::default(), None, None, Some(source)),
        };
        if capture {
            result.errors = std::mem::take(&mut source.errors);
        } else {
            self.host_errors(&source.errors)?;
        }
        // An explicit iterator stack avoids recursive evaluator calls per pipeline
        // stage. Each frame owns only one input object's bounded output batch.
        let mut pending = vec![source.values.into_iter()];
        while !pending.is_empty() {
            self.step()?;
            sink.poll_native_output(self.output)?;
            let index = pending.len() - 1;
            let Some(item) = pending[index].next() else {
                if index == 0 {
                    if let Some((base, retained, revision, growth)) = &mut ephemeral {
                        // All frames for the preceding input have drained. Only
                        // callback-retained state survives; work/output counters
                        // remain cumulative and are never reset here.
                        // $_ has been restored. Only durable binding changes
                        // invalidate the snapshot; native API handles retain
                        // their separate heap budget rather than owned fields.
                        if *revision != self.retained_revision {
                            let current = self.stream_retained_size()?;
                            *growth = (
                                current.0.saturating_sub(retained.0),
                                current.1.saturating_sub(retained.1),
                            );
                            *revision = self.retained_revision;
                        }
                        self.value_bytes = base
                            .1
                            .checked_add(growth.1)
                            .filter(|bytes| *bytes <= self.context.limits.max_output_bytes)
                            .ok_or_else(|| {
                                EngineError::new("stream retained byte limit exceeded")
                            })?;
                        if shell {
                            self.values = base
                                .0
                                .checked_add(growth.0)
                                .filter(|values| *values <= self.context.limits.max_values)
                                .ok_or_else(|| {
                                    EngineError::new("stream retained value limit exceeded")
                                })?;
                            self.steps = base.2;
                        }
                    }
                    if let Some(reader) = &mut filesystem {
                        use crate::intrinsics::filesystem::ChildItemEvent;
                        match reader.next(self.context)? {
                            Some(ChildItemEvent::Value(value)) => {
                                self.account(&value)?;
                                pending[0] = vec![value].into_iter();
                                continue;
                            }
                            Some(ChildItemEvent::Error(message)) => {
                                success = false;
                                let stop = reader.error_action_stop()
                                    || matches!(self.locals.get("erroractionpreference"),
                                        Some(Value::String(action)) if action.eq_ignore_ascii_case("Stop"));
                                let error = self.error_record("Get-ChildItem", message, stop)?;
                                if stop {
                                    result.flow = Flow::Stop(error);
                                    break;
                                }
                                self.stream_chunk(
                                    &mut sink,
                                    capture,
                                    Vec::new(),
                                    vec![error],
                                    &mut result,
                                )?;
                                continue;
                            }
                            None => filesystem = None,
                        }
                    }
                    if let Some(reader) = &mut native {
                        use crate::process::pipeline::LineEvent;
                        match reader
                            .next_with(self.context, || sink.poll_native_output(self.output))?
                        {
                            LineEvent::Output(line) => {
                                let value = Value::String(line);
                                self.account(&value)?;
                                pending[0] = vec![value].into_iter();
                                continue;
                            }
                            LineEvent::Error(bytes) => {
                                self.output.write(Stream::Error, &bytes)?;
                                continue;
                            }
                            LineEvent::Progress(completion) => {
                                self.last_exit = Some(completion.last_exit);
                                success &= completion.success;
                                continue;
                            }
                            LineEvent::Complete(completion) => {
                                self.last_exit = Some(completion.last_exit);
                                success &= completion.success;
                                native = None;
                            }
                        }
                    }
                    if let Some(lines) = &mut lines {
                        if let Some(mut output) = lines.next(self.context)? {
                            for value in &output.values {
                                self.account(value)?;
                            }
                            for message in output.errors {
                                output.error_records.push(self.error_record(
                                    "Get-Content",
                                    message,
                                    self.stop_errors(),
                                )?);
                            }
                            for error in &output.error_records {
                                self.account_error(error)?;
                            }
                            if let Some(index) = output
                                .error_records
                                .iter()
                                .position(|error| error.host_terminating)
                            {
                                result.flow = Flow::Stop(output.error_records.remove(index));
                                output.error_records.truncate(index);
                                self.stream_chunk(
                                    &mut sink,
                                    capture,
                                    output.values,
                                    output.error_records,
                                    &mut result,
                                )?;
                                success = false;
                                break;
                            }
                            if !output.error_records.is_empty() {
                                success = false;
                                if stages.is_empty() {
                                    self.stream_chunk(
                                        &mut sink,
                                        capture,
                                        Vec::new(),
                                        output.error_records,
                                        &mut result,
                                    )?;
                                } else if capture {
                                    result.errors.extend(output.error_records);
                                } else {
                                    self.host_errors(&output.error_records)?;
                                }
                            }
                            pending[0] = output.values.into_iter();
                            continue;
                        }
                    }
                    lines = None;
                    filesystem = None;
                }
                pending.pop();
                continue;
            };
            if index == stages.len() {
                self.stream_chunk(&mut sink, capture, vec![item], Vec::new(), &mut result)?;
                continue;
            }
            let last_stage = index + 1 == stages.len();
            let (name, args, first) = &mut stages[index];
            self.success = true;
            let (mut output, mut flow) = self.transform(name, args, std::slice::from_ref(&item))?;
            if self.stop_errors()
                && !matches!(
                    name.as_str(),
                    "write-error" | "where-object" | "foreach-object"
                )
            {
                for error in &mut output.error_records {
                    error.host_terminating = true;
                }
                if let Some(index) = output
                    .error_records
                    .iter()
                    .position(|error| error.host_terminating)
                {
                    flow = Flow::Stop(output.error_records.remove(index));
                    output.error_records.truncate(index);
                }
            }
            success &= self.success;
            for value in &output.values {
                self.account(value)?;
            }
            for error in &output.error_records {
                self.account_error(error)?;
            }
            if name == "select-object" && !output.error_records.is_empty() {
                success = false;
            }
            if last_stage {
                self.stream_chunk(
                    &mut sink,
                    capture,
                    Vec::new(),
                    output.error_records,
                    &mut result,
                )?;
            } else if capture {
                result.errors.extend(output.error_records);
            } else {
                self.host_errors(&output.error_records)?;
            }
            // First 0 drains upstream in PowerShell; positive First stops when
            // that many non-null input objects have reached Select, even when
            // ExpandProperty emits several objects (or none).
            let stop = match first {
                Some(count) if *count > 0 && !matches!(item, Value::Null | Value::NoOutput) => {
                    *count -= 1;
                    *count == 0
                }
                _ => false,
            };
            if stop || !matches!(flow, Flow::Next) {
                if let Some(mut reader) = native.take() {
                    if let Some(completion) = reader.stop(self.context, self.output)? {
                        self.last_exit = Some(completion.last_exit);
                        success &= completion.success;
                    }
                }
                lines = None;
                filesystem = None;
                for frame in &mut pending {
                    *frame = Vec::new().into_iter();
                }
            }
            if !matches!(flow, Flow::Next) {
                if matches!(flow, Flow::Stop(_)) {
                    success = false;
                }
                result.flow = flow;
            }
            pending.push(std::mem::take(&mut output.values).into_iter());
        }
        sink.finish(self.output)?;
        if let Some(completion) = sink.native_completion() {
            self.last_exit = Some(completion.last_exit);
            success &= completion.success;
        }
        self.success = success;
        Ok(result)
    }

    fn native_segment(
        &mut self,
        pipeline: &Pipeline,
        span: std::ops::Range<usize>,
        source: Run,
        mut sink: crate::sinks::PreparedSink,
        capture: bool,
        success: bool,
    ) -> Result<Run, EngineError> {
        use crate::process::pipeline::{LineEvent, NativeLines, NativePipeline};
        let (start, end) = (span.start, span.end);
        let commands = self.native_commands(&pipeline.stages[start..end], start > 0)?;
        let input = if start > 0 {
            let bytes = crate::formatter::native_input(&source.values, self.context)?;
            self.reserve(0, bytes.len())?;
            Some(bytes)
        } else {
            None
        };
        let raw = end == pipeline.stages.len() && !capture;
        if raw {
            self.flush_output()?;
        }
        let mut process = NativePipeline::start(
            &commands,
            input,
            self.context,
            raw && self.context.native_console,
        )?;
        if raw {
            let mut sink = sink;
            {
                let mut output = NativeOutput {
                    sink: &mut sink,
                    output: self.output,
                    bytes: &mut self.value_bytes,
                    maximum: self.context.limits.max_output_bytes,
                };
                while let Some(chunk) = process.next(self.context)? {
                    output.write(chunk.stream, &chunk.bytes)?;
                }
            }
            let completion = process.finish(self.context)?;
            self.last_exit = Some(completion.last_exit);
            self.success = success && completion.success;
            return Ok(Run::default());
        }
        let mut tail = Pipeline {
            stages: vec![Stage::Expression(Expr::Literal(Value::NoOutput))],
            redirections: Vec::new(),
        };
        tail.stages.extend_from_slice(&pipeline.stages[end..]);
        let mut native = NativeLines::new(process);
        if tail.stages.len() == 1 || has_streaming_tail(&tail) {
            return self.stream_tail(&tail, StreamSource::Native(native), sink, capture, success);
        }
        let mut values = Vec::new();
        let completion = loop {
            match native.next_with(self.context, || sink.poll_native_output(self.output))? {
                LineEvent::Output(line) => {
                    let value = Value::String(line);
                    self.account(&value)?;
                    values.push(value);
                }
                LineEvent::Error(bytes) => self.output.write(Stream::Error, &bytes)?,
                LineEvent::Progress(completion) => self.last_exit = Some(completion.last_exit),
                LineEvent::Complete(completion) => break completion,
            }
        };
        self.last_exit = Some(completion.last_exit);
        tail.stages[0] = Stage::Expression(Expr::Literal(Value::Array(values)));
        let result = self.pipeline_to(&tail, capture, Some(sink))?;
        self.success &= success && completion.success;
        Ok(result)
    }

    fn stream_chunk(
        &mut self,
        sink: &mut crate::sinks::PreparedSink,
        capture: bool,
        values: Vec<Value>,
        errors: Vec<NativeErrorRecord>,
        result: &mut Run,
    ) -> Result<(), EngineError> {
        self.context.check_cancelled()?;
        if capture {
            let (mut values, mut errors) =
                sink.collect_chunk(values, errors, &mut self.output_session, self.output)?;
            result.values.append(&mut values);
            result.errors.append(&mut errors);
            Ok(())
        } else {
            sink.write_structured_chunk(&values, &errors, &mut self.output_session, self.output)
        }
    }

    fn callback(&mut self, script: &Script, item: Value) -> Result<Run, EngineError> {
        let previous = self.locals.insert("_".into(), item);
        let result = self.script(script, true);
        match previous {
            Some(previous) => {
                self.locals.insert("_".into(), previous);
            }
            None => {
                self.locals.remove("_");
            }
        }
        result
    }

    fn transform(
        &mut self,
        name: &str,
        args: &BoundArgs,
        input: &[Value],
    ) -> Result<(CommandOutput, Flow), EngineError> {
        let mut result = CommandOutput::default();
        let mut flow = Flow::Next;
        let input = if matches!(
            name,
            "where-object" | "select-object" | "sort-object" | "measure-object"
        ) {
            args.get("inputobject")
                .map(std::slice::from_ref)
                .unwrap_or(input)
        } else {
            input
        };
        match name {
            "write-host" => {
                let bytes = host_message(args, self.context.limits.max_output_bytes)?;
                self.output.write_host(&bytes)?;
            }
            "write-warning" => {
                let message = args
                    .get("message")
                    .or_else(|| args.positional.first())
                    .ok_or_else(|| EngineError::new("Write-Warning requires a message"))?;
                result.warnings.push(message.text()?);
            }
            "clear-host" => {
                if !self.context.clear_host
                    || !input.is_empty()
                    || !args.positional.is_empty()
                    || !args.named.is_empty()
                {
                    return Err(EngineError::new(
                        "Clear-Host requires an interactive host and no arguments/input",
                    ));
                }
                self.output.clear_host()?;
            }
            "write-output" => {
                let values = if let Some(value) = args.get("inputobject") {
                    if !args.positional.is_empty() {
                        return Err(EngineError::new("InputObject specified twice"));
                    }
                    vec![self.clone_value(value)?]
                } else if args.positional.is_empty() {
                    self.clone_values(input)?
                } else {
                    if args.flag("noenumerate") && args.positional.len() > 1 {
                        vec![Value::Array(self.clone_values(&args.positional)?)]
                    } else {
                        self.clone_values(&args.positional)?
                    }
                };
                for value in values {
                    if args.flag("noenumerate") {
                        if !matches!(value, Value::NoOutput) {
                            result.values.push(value);
                        }
                    } else {
                        result.values.extend(enumerate(value));
                    }
                }
            }
            "where-object"
                if args.get("filterscript").is_none()
                    && !matches!(args.positional.first(), Some(Value::Block(_))) =>
            {
                result = self.where_property(args, input)?;
            }
            "where-object" | "foreach-object" => {
                if name == "where-object" && args.positional.len() > 1 {
                    return Err(EngineError::new(
                        "FilterScript accepts one positional block",
                    ));
                }
                if name == "where-object"
                    && args
                        .named
                        .keys()
                        .any(|name| name != "filterscript" && name != "inputobject")
                {
                    return Err(EngineError::new(
                        "FilterScript cannot be combined with property operators",
                    ));
                }
                let parameter = if name == "where-object" {
                    "filterscript"
                } else {
                    "process"
                };
                let block = args
                    .get(parameter)
                    .or_else(|| args.positional.first())
                    .ok_or_else(|| EngineError::new("a process block is required"))?;
                if args.get(parameter).is_some() && !args.positional.is_empty() {
                    return Err(EngineError::new("process block specified twice"));
                }
                let Value::Block(block) = block else {
                    return Err(EngineError::new("expected a literal process block"));
                };
                for item in input {
                    self.step()?;
                    let item_value = self.clone_value(item)?;
                    let mut run = self.callback(block, item_value)?;
                    result.error_records.append(&mut run.errors);
                    if name == "where-object" {
                        if !matches!(run.flow, Flow::Stop(_)) && truth(&collapse(run.values)) {
                            result.values.push(self.clone_value(item)?);
                        }
                    } else {
                        result.values.append(&mut run.values);
                    }
                    if matches!(run.flow, Flow::Exit(_) | Flow::Stop(_)) {
                        flow = run.flow;
                        break;
                    }
                    if matches!(flow, Flow::Next) {
                        self.success = true;
                    }
                }
            }
            "select-object" => {
                let first = args
                    .get("first")
                    .map(integer)
                    .transpose()?
                    .unwrap_or(i64::MAX);
                if first < 0 {
                    return Err(EngineError::new("First must be nonnegative"));
                }
                let properties = selection_properties(args)?;
                if args.get("expandproperty").is_some() && !properties.is_empty() {
                    return Err(EngineError::new(
                        "combined Property and ExpandProperty is unsupported",
                    ));
                }
                let limit = usize::try_from(first).unwrap_or(usize::MAX);
                for item in input
                    .iter()
                    .filter(|value| !matches!(value, Value::Null | Value::NoOutput))
                    .take(limit)
                {
                    self.step()?;
                    if let Some(property) = args.get("expandproperty") {
                        let name = property.text()?;
                        if let Some(value) = self.adapted_property(item, &name)? {
                            result.values.extend(
                                enumerate(value)
                                    .into_iter()
                                    .filter(|value| !matches!(value, Value::Null)),
                            );
                        } else {
                            result.error_records.push(self.error_record(
                                "Select-Object",
                                format!("Property \"{name}\" cannot be found."),
                                false,
                            )?);
                        }
                    } else if properties.is_empty() {
                        result.values.push(self.clone_value(item)?);
                    } else {
                        let mut fields = BTreeMap::new();
                        let mut property_order = Vec::new();
                        for (name, calculation) in &properties {
                            self.reserve(
                                0,
                                name.len()
                                    .checked_mul(2)
                                    .ok_or_else(|| EngineError::new("display size overflow"))?,
                            )?;
                            let resolved = if calculation.is_some() {
                                name.clone()
                            } else {
                                projection_property_name(item, name)
                            };
                            let value = if let Some(script) = calculation {
                                let item = self.clone_value(item)?;
                                let run = self.callback(script, item)?;
                                if !run.errors.is_empty() || !matches!(run.flow, Flow::Next) {
                                    return Err(EngineError::new(
                                        "calculated property failed its pure expression contract",
                                    ));
                                }
                                match collapse(run.values) {
                                    Value::NoOutput => Value::Null,
                                    value => value,
                                }
                            } else {
                                self.adapted_property(item, name)?.unwrap_or(Value::Null)
                            };
                            fields.insert(resolved.clone(), value);
                            property_order.push(resolved);
                        }
                        let order_bytes = property_order.iter().try_fold(
                            property_order
                                .len()
                                .checked_mul(std::mem::size_of::<String>())
                                .ok_or_else(|| EngineError::new("display size overflow"))?,
                            |bytes, property| {
                                bytes
                                    .checked_add(property.len())
                                    .ok_or_else(|| EngineError::new("display size overflow"))
                            },
                        )?;
                        self.reserve(0, order_bytes)?;
                        result.values.push(Value::Object(
                            NativeObject::new(ObjectKind::Selected, fields)
                                .with_display(ObjectDisplay::Selected { property_order }),
                        ));
                    }
                }
            }
            "sort-object" => {
                let columns = property_names(args)?.len().max(1);
                let comparison_budget = input
                    .len()
                    .checked_mul(
                        usize::try_from(usize::BITS - input.len().leading_zeros())
                            .unwrap_or(usize::MAX),
                    )
                    .and_then(|work| work.checked_mul(columns))
                    .ok_or_else(|| EngineError::new("sort step limit exceeded"))?;
                self.steps = self
                    .steps
                    .checked_add(comparison_budget)
                    .filter(|steps| *steps <= self.context.limits.max_steps)
                    .ok_or_else(|| EngineError::new("sort step limit exceeded"))?;
                for item in input {
                    self.account(item)?;
                }
                result.values = ordered_values(args, input, self.context)?;
            }
            "measure-object" => {
                let properties = self.properties(args)?;
                if properties.len() > 1 {
                    return Err(EngineError::new("only one measure property is supported"));
                }
                let mut count = 0i32;
                let mut sum = 0.0;
                let mut minimum = None;
                let mut maximum = None;
                let mut variance = 0.0;
                let requested = |name| args.flag(name) || args.flag("allstats");
                for item in input {
                    self.step()?;
                    let value = if let Some(property) = properties.first() {
                        let Some(value) = self.adapted_property(item, property)? else {
                            continue;
                        };
                        value
                    } else {
                        self.clone_value(item)?
                    };
                    if properties.is_empty() && matches!(value, Value::Null | Value::NoOutput) {
                        continue;
                    }
                    count = count
                        .checked_add(1)
                        .ok_or_else(|| EngineError::new("count overflow"))?;
                    if ["sum", "minimum", "maximum", "average", "standarddeviation"]
                        .iter()
                        .any(|name| requested(name))
                    {
                        let number = measure_number(&value)?;
                        let previous = sum;
                        if requested("sum")
                            || requested("average")
                            || requested("standarddeviation")
                        {
                            sum += number;
                            if !sum.is_finite() {
                                return Err(EngineError::new(
                                    "measure finite Double sum limit exceeded",
                                ));
                            }
                        }
                        if requested("standarddeviation") && count > 1 {
                            let count = count as f64;
                            let delta = number - previous / (count - 1.0);
                            variance *= (count - 2.0) / (count - 1.0);
                            variance += delta * delta / count;
                            if !variance.is_finite() {
                                return Err(EngineError::new(
                                    "measure finite Double variance limit exceeded",
                                ));
                            }
                        }
                        if matches!(value, Value::Null | Value::NoOutput) {
                            minimum = minimum.filter(|old| *old <= 0.0);
                            maximum = maximum.filter(|old| *old >= 0.0);
                        } else {
                            minimum = Some(minimum.map_or(number, |old: f64| {
                                if number < old {
                                    number
                                } else {
                                    old
                                }
                            }));
                            maximum = Some(maximum.map_or(number, |old: f64| {
                                if number > old {
                                    number
                                } else {
                                    old
                                }
                            }));
                        }
                    }
                }
                if !properties.is_empty() && count == 0 {
                    return Ok((result, flow));
                }
                let mut fields = BTreeMap::new();
                fields.insert("Count".into(), Value::Int32(count));
                if let Some(property) = properties.first() {
                    self.reserve(0, property.len())?;
                }
                fields.insert(
                    "Sum".into(),
                    if requested("sum") {
                        Value::Float(sum)
                    } else {
                        Value::Null
                    },
                );
                fields.insert(
                    "Average".into(),
                    if requested("average") && count != 0 {
                        Value::Float(sum / count as f64)
                    } else {
                        Value::Null
                    },
                );
                fields.insert(
                    "Maximum".into(),
                    maximum
                        .filter(|_| requested("maximum"))
                        .map(Value::Float)
                        .unwrap_or(Value::Null),
                );
                fields.insert(
                    "Minimum".into(),
                    minimum
                        .filter(|_| requested("minimum"))
                        .map(Value::Float)
                        .unwrap_or(Value::Null),
                );
                fields.insert(
                    "StandardDeviation".into(),
                    if requested("standarddeviation") {
                        Value::Float(variance.sqrt())
                    } else {
                        Value::Null
                    },
                );
                fields.insert(
                    "Property".into(),
                    properties
                        .first()
                        .cloned()
                        .map(Value::String)
                        .unwrap_or(Value::Null),
                );
                result.values.push(Value::Object(NativeObject::new(
                    ObjectKind::Measure,
                    fields,
                )));
            }
            "write-error" => {
                if args.get("message").is_some() && !args.positional.is_empty() {
                    return Err(EngineError::new("Message specified twice"));
                }
                let message = args.string("message", 0)?;
                let action = args
                    .get("erroraction")
                    .or_else(|| self.locals.get("erroractionpreference"))
                    .map(Value::text)
                    .transpose()?
                    .unwrap_or_else(|| "Continue".into());
                match action.to_ascii_lowercase().as_str() {
                    "continue" => result.error_records.push(self.error_record(
                        "Write-Error",
                        message,
                        false,
                    )?),
                    "silentlycontinue" | "ignore" => {
                        self.success = false;
                    }
                    "stop" => {
                        self.success = false;
                        flow = Flow::Stop(self.error_record("Write-Error", message, true)?);
                    }
                    _ => return Err(EngineError::new("unsupported ErrorAction")),
                }
            }
            _ => return Err(EngineError::new("unknown transform")),
        }
        Ok((result, flow))
    }
}

struct NativeOutput<'a> {
    sink: &'a mut crate::sinks::PreparedSink,
    output: &'a mut dyn Output,
    bytes: &'a mut usize,
    maximum: usize,
}

impl Output for NativeOutput<'_> {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        *self.bytes = self
            .bytes
            .checked_add(bytes.len())
            .filter(|bytes| *bytes <= self.maximum)
            .ok_or_else(|| EngineError::new("native output byte limit exceeded"))?;
        match stream {
            Stream::Output => self.sink.write_native(bytes, &[], self.output),
            Stream::Error => self.sink.write_native(&[], bytes, self.output),
        }
    }
}

pub(crate) fn selection_properties(
    args: &BoundArgs,
) -> Result<Vec<(String, Option<Script>)>, EngineError> {
    let Some(value) = args.get("property").or_else(|| args.positional.first()) else {
        return Ok(Vec::new());
    };
    let values = match value {
        Value::Array(values) => values.as_slice(),
        value => std::slice::from_ref(value),
    };
    let mut result = Vec::new();
    for value in values {
        let property = match value {
            Value::String(name) if !name.is_empty() && !name.contains(['*', '?', '[']) => {
                (name.clone(), None)
            }
            Value::Record(fields) => {
                let mut name = None;
                let mut expression = None;
                for (key, value) in fields {
                    match key.to_ascii_lowercase().as_str() {
                        "n" | "name" | "l" | "label" if name.is_none() => name = Some(value),
                        "e" | "expression" if expression.is_none() => expression = Some(value),
                        _ => return Err(EngineError::new("unsupported calculated property key")),
                    }
                }
                let (Some(Value::String(name)), Some(Value::Block(script))) = (name, expression)
                else {
                    return Err(EngineError::new(
                        "calculated properties require Name and a literal Expression block",
                    ));
                };
                if name.is_empty() || !name.is_ascii() {
                    return Err(EngineError::new(
                        "calculated property names must be nonempty ASCII",
                    ));
                }
                (name.clone(), Some(script.clone()))
            }
            _ => return Err(EngineError::new("unsupported projection property")),
        };
        if result
            .iter()
            .any(|(name, _): &(String, Option<Script>)| name.eq_ignore_ascii_case(&property.0))
        {
            return Err(EngineError::new("duplicate projection property names"));
        }
        result.push(property);
    }
    Ok(result)
}

pub(crate) fn where_filter(args: &BoundArgs) -> Result<(String, BinaryOp, Value), EngineError> {
    if args.get("filterscript").is_some() {
        return Err(EngineError::new(
            "FilterScript cannot be combined with property operators",
        ));
    }
    let mut positional = args.positional.iter();
    let property = args
        .get("property")
        .or_else(|| positional.next())
        .ok_or_else(|| EngineError::new("Where-Object requires Property"))?;
    if where_presence(args) {
        let Value::String(property) = property else {
            return Err(EngineError::new("Property must be a string"));
        };
        if property.is_empty() || property.contains(['*', '?', '[']) {
            return Err(EngineError::new(
                "wildcard or empty Property is unsupported",
            ));
        }
        return Ok((property.clone(), BinaryOp::Eq, Value::Bool(true)));
    }
    let value = args
        .get("value")
        .or_else(|| positional.next())
        .ok_or_else(|| EngineError::new("Where-Object requires Value"))?;
    if positional.next().is_some() {
        return Err(EngineError::new(
            "too many positional Where-Object arguments",
        ));
    }
    let Value::String(property) = property else {
        return Err(EngineError::new("Property must be a string"));
    };
    if property.is_empty() || property.contains(['*', '?', '[']) {
        return Err(EngineError::new(
            "wildcard or empty Property is unsupported",
        ));
    }
    let mut selected = None;
    for (name, operator) in [
        ("contains", BinaryOp::Contains),
        ("match", BinaryOp::Match),
        ("notmatch", BinaryOp::NotMatch),
        ("cmatch", BinaryOp::CMatch),
        ("cnotmatch", BinaryOp::CNotMatch),
        ("is", BinaryOp::Is),
        ("isnot", BinaryOp::IsNot),
        ("notcontains", BinaryOp::NotContains),
        ("in", BinaryOp::In),
        ("notin", BinaryOp::NotIn),
        ("ccontains", BinaryOp::CContains),
        ("cnotcontains", BinaryOp::CNotContains),
        ("cin", BinaryOp::CIn),
        ("cnotin", BinaryOp::CNotIn),
        ("like", BinaryOp::Like),
        ("notlike", BinaryOp::NotLike),
        ("clike", BinaryOp::CLike),
        ("cnotlike", BinaryOp::CNotLike),
        ("eq", BinaryOp::Eq),
        ("ne", BinaryOp::Ne),
        ("gt", BinaryOp::Gt),
        ("ge", BinaryOp::Ge),
        ("lt", BinaryOp::Lt),
        ("le", BinaryOp::Le),
        ("ceq", BinaryOp::CEq),
        ("cne", BinaryOp::CNe),
        ("cgt", BinaryOp::CGt),
        ("cge", BinaryOp::CGe),
        ("clt", BinaryOp::CLt),
        ("cle", BinaryOp::CLe),
    ] {
        if let Some(value) = args.get(name) {
            if !matches!(value, Value::Bool(true)) || selected.replace(operator).is_some() {
                return Err(EngineError::new(
                    "exactly one enabled Where-Object operator is required",
                ));
            }
        }
    }
    Ok((
        property.clone(),
        selected.ok_or_else(|| EngineError::new("Where-Object requires an operator"))?,
        value.clone(),
    ))
}

pub(crate) fn where_presence(args: &BoundArgs) -> bool {
    args.named
        .keys()
        .all(|key| key == "property" || key == "not" || key == "inputobject")
        && args
            .get("not")
            .is_none_or(|value| matches!(value, Value::Bool(true)))
        && args.positional.len() == usize::from(args.get("property").is_none())
}

pub(crate) fn where_membership_filter(
    args: &BoundArgs,
) -> Result<(String, BinaryOp, Value), EngineError> {
    where_filter(args)
}

pub(crate) fn adapted_membership_property(value: &Value, name: &str) -> Result<Value, EngineError> {
    if let Some(value) = value.property(name) {
        return Ok(value.clone());
    }
    if matches!(
        (value, name.to_ascii_lowercase().as_str()),
        (Value::Array(_), "count" | "length")
            | (Value::String(_), "length")
            | (Value::Record(_), "count")
    ) || matches!((value, name.to_ascii_lowercase().as_str()),
        (Value::Object(object), "count") if object.kind == ObjectKind::OrderedHashtable)
    {
        member(value, name)
    } else {
        Ok(Value::Null)
    }
}

pub(crate) fn projection_property_name(value: &Value, name: &str) -> String {
    let fields = match value {
        Value::Record(fields) | Value::Object(NativeObject { fields, .. }) => Some(fields),
        _ => None,
    };
    if let Some((actual, _)) = fields.and_then(|fields| {
        fields
            .iter()
            .find(|(actual, _)| actual.as_str() == name)
            .or_else(|| {
                fields
                    .iter()
                    .find(|(actual, _)| property_name_eq(actual, name))
            })
    }) {
        return actual.clone();
    }
    match (value, name.to_ascii_lowercase().as_str()) {
        (Value::Array(_), "count") | (Value::Record(_), "count") => "Count".into(),
        (Value::Array(_) | Value::String(_), "length") => "Length".into(),
        _ => name.into(),
    }
}

fn membership_scalar(value: &Value) -> Result<(), EngineError> {
    match value {
        Value::NoOutput | Value::Null | Value::Bool(_) | Value::Int32(_) | Value::Int(_) => Ok(()),
        Value::UInt64(value) if i64::try_from(*value).is_ok() => Ok(()),
        Value::Float(value) if value.is_finite() => Ok(()),
        Value::String(value) if value.bytes().all(|byte| (32..=126).contains(&byte)) => Ok(()),
        _ => Err(EngineError::new("membership requires proven primitive scalars and printable ASCII string comparison; object identity/culture-sensitive domains are unsupported")),
    }
}

fn integral_text(text: &str) -> Result<Option<i64>, EngineError> {
    let text = text.trim_matches(' ');
    if text.is_empty() {
        return Ok(Some(0));
    }
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return text
            .parse::<i64>()
            .map(Some)
            .map_err(|_| EngineError::new("numeric coercion exceeds the admitted Int64 range"));
    }
    if text
        .as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_digit() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return Err(EngineError::new(
            "numeric coercion requires integral decimal text",
        ));
    }
    Ok(None)
}

fn measure_number(value: &Value) -> Result<f64, EngineError> {
    let number = match value {
        Value::Null | Value::NoOutput => 0.0,
        Value::Int(value) => *value as f64,
        Value::Int32(value) => f64::from(*value),
        Value::UInt64(value) => *value as f64,
        Value::Float(value) => *value,
        Value::Bool(value) => f64::from(u8::from(*value)),
        Value::String(value) => {
            let text = value.trim_matches(|ch: char| ch.is_ascii_whitespace());
            if text.is_empty() {
                return Ok(0.0);
            }
            if text.len() > 1024 || !text.is_ascii() {
                return Err(EngineError::new(
                    "measure numeric text requires the bounded ASCII conversion domain",
                ));
            }
            let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
            if let Some(hex) = unsigned
                .strip_prefix("0x")
                .or_else(|| unsigned.strip_prefix("0X"))
            {
                let integer = i64::from_str_radix(hex, 16).map_err(|_| {
                    EngineError::new(
                        "measure hexadecimal text is outside the qualified Int64 range",
                    )
                })?;
                let value = integer as f64;
                return Ok(if text.starts_with('-') { -value } else { value });
            }
            if !text.bytes().all(|byte| b"0123456789+-.eE,".contains(&byte))
                || !unsigned
                    .as_bytes()
                    .first()
                    .is_some_and(|byte| byte.is_ascii_digit() || *byte == b'.')
            {
                return Err(EngineError::new("measure requires finite numeric input"));
            }
            if let Some(index) = text.find(',') {
                let integer = text.split(['.', 'e', 'E']).next().unwrap_or(text);
                if index >= integer.len() || integer.split(',').any(str::is_empty) {
                    return Err(EngineError::new(
                        "measure numeric grouping is outside the qualified domain",
                    ));
                }
            }
            text.replace(',', "")
                .parse::<f64>()
                .map_err(|_| EngineError::new("measure requires finite numeric input"))?
        }
        _ => return Err(EngineError::new("measure requires primitive numeric input")),
    };
    if !number.is_finite() {
        return Err(EngineError::new("measure requires finite numeric input"));
    }
    Ok(number)
}

fn primitive_text(value: &Value) -> Result<Cow<'_, str>, EngineError> {
    match value {
        Value::String(value) => Ok(Cow::Borrowed(value)),
        Value::Int(value) => Ok(Cow::Owned(value.to_string())),
        Value::Int32(value) => Ok(Cow::Owned(value.to_string())),
        Value::UInt64(value) => Ok(Cow::Owned(value.to_string())),
        Value::Float(value) if value.is_finite() => Ok(Cow::Owned(
            crate::intrinsics::json::float_text(*value, false),
        )),
        Value::Bool(value) => Ok(Cow::Borrowed(if *value { "True" } else { "False" })),
        _ => Err(EngineError::new("unsupported primitive string coercion")),
    }
}

fn membership_equal(left: &Value, right: &Value, sensitive: bool) -> Result<bool, EngineError> {
    if matches!(left, Value::Null | Value::NoOutput)
        || matches!(right, Value::Null | Value::NoOutput)
    {
        return Ok(matches!(left, Value::Null | Value::NoOutput)
            && matches!(right, Value::Null | Value::NoOutput));
    }
    match left {
        Value::Bool(left) => Ok(*left == truth(right)),
        left if left.as_integer().is_some() => match right {
            right if right.as_integer().is_some() => Ok(left.as_integer() == right.as_integer()),
            Value::Bool(right) => Ok(left.as_integer() == Some(i64::from(*right))),
            Value::String(right) => Ok(integral_text(right)? == left.as_integer()),
            Value::Float(right)
                if right.is_finite() && left.as_integer().unwrap().unsigned_abs() <= 1u64 << 53 =>
            {
                Ok(left.as_integer().unwrap() as f64 == *right)
            }
            _ => Err(EngineError::new("unsupported numeric membership coercion")),
        },
        Value::Float(left) if left.is_finite() => Ok(*left == measure_number(right)?),
        Value::String(left) => {
            let right = primitive_text(right)?;
            Ok(if sensitive {
                left == right.as_ref()
            } else {
                left.eq_ignore_ascii_case(&right)
            })
        }
        _ => Err(EngineError::new("unsupported membership comparison")),
    }
}

pub(crate) fn membership(
    left: &Value,
    operator: BinaryOp,
    right: &Value,
) -> Result<bool, EngineError> {
    let reverse = matches!(
        operator,
        BinaryOp::In | BinaryOp::NotIn | BinaryOp::CIn | BinaryOp::CNotIn
    );
    let sensitive = matches!(
        operator,
        BinaryOp::CContains | BinaryOp::CNotContains | BinaryOp::CIn | BinaryOp::CNotIn
    );
    let negate = matches!(
        operator,
        BinaryOp::NotContains | BinaryOp::NotIn | BinaryOp::CNotContains | BinaryOp::CNotIn
    );
    if !matches!(
        operator,
        BinaryOp::Contains
            | BinaryOp::NotContains
            | BinaryOp::In
            | BinaryOp::NotIn
            | BinaryOp::CContains
            | BinaryOp::CNotContains
            | BinaryOp::CIn
            | BinaryOp::CNotIn
    ) {
        return Err(EngineError::new("not a membership operator"));
    }
    let (collection, needle) = if reverse {
        (right, left)
    } else {
        (left, right)
    };
    membership_scalar(needle)?;
    let values = match collection {
        Value::NoOutput => &[],
        Value::Array(values) => values.as_slice(),
        value => std::slice::from_ref(value),
    };
    for value in values {
        membership_scalar(value)?;
    }
    for value in values {
        if membership_equal(value, needle, sensitive)? {
            return Ok(!negate);
        }
    }
    Ok(negate)
}

#[derive(Clone)]
enum GlobToken {
    Literal(u16),
    One,
    Many,
    Class(Vec<(u16, u16)>),
}

struct Glob {
    tokens: Vec<GlobToken>,
    sensitive: bool,
    fast: Option<(String, bool)>,
}

fn glob_error(pattern: &str) -> EngineError {
    EngineError::new(format!(
        "The specified wildcard character pattern is not valid: {pattern}"
    ))
}

fn compile_glob(pattern: &str, sensitive: bool) -> Result<Glob, EngineError> {
    let units: Vec<_> = pattern.encode_utf16().collect();
    if units.len() > 4096 {
        return Err(EngineError::new(
            "wildcard pattern exceeds the admitted complexity limit",
        ));
    }
    let first_special = pattern.find(['*', '?', '[', ']', '`']);
    let fast = match first_special {
        None => Some((pattern.to_owned(), false)),
        Some(index) if index + 1 == pattern.len() && pattern.ends_with('*') && index != 0 => {
            Some((pattern[..index].to_owned(), true))
        }
        _ => None,
    };
    let mut tokens = Vec::new();
    let mut class_work = 0usize;
    let mut index = 0;
    while index < units.len() {
        match units[index] {
            42 => {
                if !matches!(tokens.last(), Some(GlobToken::Many)) {
                    tokens.push(GlobToken::Many);
                }
                index += 1;
            }
            63 => {
                tokens.push(GlobToken::One);
                index += 1;
            }
            96 => {
                if index + 1 < units.len() {
                    index += 1;
                    tokens.push(GlobToken::Literal(units[index]));
                } else if units.len() != 1 {
                    tokens.push(GlobToken::Literal(96));
                }
                index += 1;
            }
            91 => {
                index += 1;
                let mut characters = Vec::new();
                let mut first = true;
                let mut closed = false;
                while index < units.len() {
                    let mut unit = units[index];
                    if unit == 93 && !first {
                        index += 1;
                        closed = true;
                        break;
                    }
                    let escaped = unit == 96;
                    if escaped {
                        index += 1;
                        if index == units.len() {
                            break;
                        }
                        unit = units[index];
                    }
                    characters.push((unit, unit == 45 && !escaped));
                    first = false;
                    index += 1;
                }
                if !closed {
                    return Err(glob_error(pattern));
                }
                let mut ranges = Vec::new();
                let mut item = 0;
                while item < characters.len() {
                    if item + 2 < characters.len() && characters[item + 1].1 {
                        let (start, end) = (characters[item].0, characters[item + 2].0);
                        if start > end {
                            return Err(glob_error(pattern));
                        }
                        ranges.push((start, end));
                        item += 3;
                    } else {
                        ranges.push((characters[item].0, characters[item].0));
                        item += 1;
                    }
                }
                if !sensitive {
                    let mut normalized = Vec::new();
                    for (start, end) in ranges {
                        class_work = class_work.checked_add(usize::from(end) - usize::from(start) + 1)
                            .filter(|work| *work <= 65_536)
                            .ok_or_else(|| EngineError::new("wildcard character classes exceed the admitted complexity limit"))?;
                        for unit in start..=end {
                            normalized.push(lower_unit(unit));
                        }
                    }
                    normalized.sort_unstable();
                    normalized.dedup();
                    ranges = Vec::new();
                    for unit in normalized {
                        if let Some((_, end)) = ranges.last_mut() {
                            if end.checked_add(1) == Some(unit) {
                                *end = unit;
                                continue;
                            }
                        }
                        ranges.push((unit, unit));
                    }
                }
                tokens.push(GlobToken::Class(ranges));
            }
            unit => {
                tokens.push(GlobToken::Literal(unit));
                index += 1;
            }
        }
    }
    Ok(Glob {
        tokens,
        sensitive,
        fast,
    })
}

pub(crate) fn validate_runtime_text_wildcard(
    pattern: &Value,
    operator: BinaryOp,
) -> Result<(), EngineError> {
    let pattern = ps_string(pattern)?;
    let sensitive = matches!(operator, BinaryOp::CLike | BinaryOp::CNotLike);
    if compile_glob(&pattern, sensitive)?.fast.is_some() {
        return Err(EngineError::new("runtime wildcard literal/prefix patterns require known input values for linguistic comparison"));
    }
    Ok(())
}

fn lower_unit(unit: u16) -> u16 {
    char::from_u32(u32::from(unit))
        .and_then(|character| character.to_lowercase().next())
        .and_then(|character| u16::try_from(u32::from(character)).ok())
        .unwrap_or(unit)
}

impl Glob {
    fn matches(&self, text: &str) -> Result<bool, EngineError> {
        if let Some((pattern, prefix)) = &self.fast {
            if text == pattern || (*prefix && text.starts_with(pattern)) {
                return Ok(true);
            }
            if !text.bytes().all(|byte| (32..=126).contains(&byte))
                || !pattern.bytes().all(|byte| (32..=126).contains(&byte))
            {
                return Err(EngineError::new(
                    "culture-sensitive wildcard literal/prefix comparison requires fallback",
                ));
            }
            return Ok(if *prefix {
                text.get(..pattern.len()).is_some_and(|text| {
                    if self.sensitive {
                        text == pattern
                    } else {
                        text.eq_ignore_ascii_case(pattern)
                    }
                })
            } else if self.sensitive {
                text == pattern
            } else {
                text.eq_ignore_ascii_case(pattern)
            });
        }
        let mut current = vec![false; self.tokens.len() + 1];
        let mut next = vec![false; self.tokens.len() + 1];
        current[0] = true;
        let closure = |states: &mut [bool]| {
            for (index, token) in self.tokens.iter().enumerate() {
                if states[index] && matches!(token, GlobToken::Many) {
                    states[index + 1] = true;
                }
            }
        };
        closure(&mut current);
        for unit in text.encode_utf16() {
            next.fill(false);
            for (index, token) in self.tokens.iter().enumerate() {
                if !current[index] {
                    continue;
                }
                let matched = match token {
                    GlobToken::Many => {
                        next[index] = true;
                        false
                    }
                    GlobToken::One => true,
                    GlobToken::Literal(character) => {
                        if self.sensitive {
                            *character == unit
                        } else {
                            lower_unit(*character) == lower_unit(unit)
                        }
                    }
                    GlobToken::Class(ranges) => {
                        let unit = if self.sensitive {
                            unit
                        } else {
                            lower_unit(unit)
                        };
                        ranges
                            .iter()
                            .any(|(start, end)| *start <= unit && unit <= *end)
                    }
                };
                if matched {
                    next[index + 1] = true;
                }
            }
            closure(&mut next);
            std::mem::swap(&mut current, &mut next);
        }
        Ok(current[self.tokens.len()])
    }
}

pub(crate) fn selected_field_text(value: &Value) -> Result<String, EngineError> {
    match value {
        Value::Array(_) => Ok("System.Object[]".into()),
        Value::Record(_) => Ok("System.Collections.Hashtable".into()),
        Value::Object(object) if object.kind == ObjectKind::Selected => Ok(String::new()),
        value => ps_string(value),
    }
}

pub(crate) fn ps_string(value: &Value) -> Result<String, EngineError> {
    match value {
        Value::Record(_) => Ok("System.Collections.Hashtable".into()),
        Value::Array(values) => values
            .iter()
            .map(ps_string)
            .collect::<Result<Vec<_>, _>>()
            .map(|values| values.join(" ")),
        Value::Object(object) => match object.kind {
            ObjectKind::Api(_) => Err(EngineError::new(
                "native API object string conversion requires an explicit supported method",
            )),
            ObjectKind::Environment => {
                let name = value
                    .property("Name")
                    .ok_or_else(|| EngineError::new("environment entry requires Name"))?;
                let entry = value
                    .property("Value")
                    .ok_or_else(|| EngineError::new("environment entry requires Value"))?;
                Ok(format!("[{}, {}]", name.text()?, entry.text()?))
            }
            ObjectKind::OrderedHashtable => {
                Ok("System.Management.Automation.OrderedHashtable".into())
            }
            ObjectKind::Selected => {
                let Some(
                    ObjectDisplay::Selected { property_order }
                    | ObjectDisplay::Json { property_order },
                ) = &object.display
                else {
                    return Err(EngineError::new(
                        "Selected string conversion requires original property order",
                    ));
                };
                let mut fields = Vec::new();
                for name in property_order {
                    let value = value.property(name).unwrap_or(&Value::Null);
                    fields.push(format!("{name}={}", selected_field_text(value)?));
                }
                Ok(format!("@{{{}}}", fields.join("; ")))
            }
            ObjectKind::FileSystem => value
                .property("FullName")
                .ok_or_else(|| EngineError::new("filesystem conversion requires FullName"))?
                .text(),
            ObjectKind::PathInfo => value
                .property("Path")
                .ok_or_else(|| EngineError::new("PathInfo conversion requires Path"))?
                .text(),
            ObjectKind::Measure => Ok("Microsoft.PowerShell.Commands.GenericMeasureInfo".into()),
            ObjectKind::Match | ObjectKind::RegexCaptures => Err(EngineError::new(
                "MatchInfo wildcard conversion is not admitted",
            )),
        },
        Value::Block(_) => Err(EngineError::new(
            "scriptblock string conversion requires source text",
        )),
        value => value.text(),
    }
}

pub(crate) fn host_message(args: &BoundArgs, maximum: usize) -> Result<Vec<u8>, EngineError> {
    if args.get("object").is_some() && !args.positional.is_empty() {
        return Err(EngineError::new("Write-Host Object was specified twice"));
    }
    let separator = match args.get("separator") {
        None => " ",
        Some(Value::String(value)) => value,
        _ => return Err(EngineError::new("Write-Host Separator must be a string")),
    };
    let values = args
        .get("object")
        .map(std::slice::from_ref)
        .unwrap_or(&args.positional);
    let mut output = Vec::new();
    let mut first = true;
    for value in values {
        let values = match value {
            Value::Array(values) => values.as_slice(),
            value => std::slice::from_ref(value),
        };
        for value in values {
            if matches!(value, Value::Array(_)) {
                return Err(EngineError::new(
                    "nested Write-Host arrays require pwsh conversion semantics",
                ));
            }
            if !first {
                crate::sinks::bounded_extend(&mut output, separator.as_bytes(), maximum)?;
            }
            first = false;
            crate::sinks::bounded_extend(&mut output, ps_string(value)?.as_bytes(), maximum)?;
        }
    }
    if !args.flag("nonewline") {
        crate::sinks::bounded_extend(&mut output, crate::sinks::NEWLINE.as_bytes(), maximum)?;
    }
    Ok(output)
}

pub(crate) fn wildcard_supports_selected(
    pattern: &Value,
    operator: BinaryOp,
) -> Result<(), EngineError> {
    if !matches!(
        operator,
        BinaryOp::Like | BinaryOp::NotLike | BinaryOp::CLike | BinaryOp::CNotLike
    ) {
        return Err(EngineError::new("not a wildcard operator"));
    }
    let glob = compile_glob(
        &ps_string(pattern)?,
        matches!(operator, BinaryOp::CLike | BinaryOp::CNotLike),
    )?;
    if glob.fast.is_some() {
        return Err(EngineError::new("unknown Selected payload needs a general wildcard pattern, not a culture-sensitive literal/prefix"));
    }
    Ok(())
}

pub(crate) fn validate_wildcard_profile(context: &Context) -> Result<(), EngineError> {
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
                "wildcards require the pinned en-US ICU globalization profile",
            ));
        }
    }
    for name in [
        "DOTNET_SYSTEM_GLOBALIZATION_APPLOCALICU",
        "DOTNET_ICU_VERSION_OVERRIDE",
    ] {
        if context.env(name).is_some_and(|value| !value.is_empty()) {
            return Err(EngineError::new(
                "wildcards require the verified system ICU profile",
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
        // SAFETY: name is writable for exactly the number of UTF-16 units supplied.
        let count = unsafe { GetUserDefaultLocaleName(name.as_mut_ptr(), 85) };
        let count = usize::try_from(count)
            .ok()
            .filter(|count| *count > 0 && *count <= name.len())
            .ok_or_else(|| EngineError::new("cannot determine wildcard culture"))?;
        if String::from_utf16(&name[..count - 1])
            .map_or(true, |name| !name.eq_ignore_ascii_case("en-US"))
        {
            return Err(EngineError::new(
                "wildcards currently require the en-US user locale",
            ));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        Err(EngineError::new(
            "wildcard culture profile is currently qualified on Windows only",
        ))
    }
}

pub(crate) fn wildcard(
    value: &Value,
    operator: BinaryOp,
    pattern: &Value,
) -> Result<Value, EngineError> {
    if !matches!(
        operator,
        BinaryOp::Like | BinaryOp::NotLike | BinaryOp::CLike | BinaryOp::CNotLike
    ) {
        return Err(EngineError::new("not a wildcard operator"));
    }
    let pattern = ps_string(pattern)?;
    let glob = compile_glob(
        &pattern,
        matches!(operator, BinaryOp::CLike | BinaryOp::CNotLike),
    )?;
    let negate = matches!(operator, BinaryOp::NotLike | BinaryOp::CNotLike);
    match value {
        Value::NoOutput => Ok(Value::Array(Vec::new())),
        Value::Array(values) => {
            let mut selected = Vec::new();
            for value in values {
                let text = ps_string(value)?;
                if glob.matches(&text)? != negate {
                    selected.push(Value::String(text));
                }
            }
            Ok(Value::Array(selected))
        }
        value => glob
            .matches(&ps_string(value)?)
            .map(|matched| Value::Bool(matched != negate)),
    }
}

fn collapse(mut values: Vec<Value>) -> Value {
    match values.len() {
        0 => Value::NoOutput,
        1 => values.remove(0),
        _ => Value::Array(values),
    }
}

fn enumerate(value: Value) -> Vec<Value> {
    match value {
        Value::NoOutput => Vec::new(),
        Value::Array(values) => values
            .into_iter()
            .filter(|value| !matches!(value, Value::NoOutput))
            .collect(),
        value => vec![value],
    }
}

pub(crate) fn truth(value: &Value) -> bool {
    match value {
        Value::Null | Value::NoOutput => false,
        Value::Bool(value) => *value,
        Value::Int32(value) => *value != 0,
        Value::Int(value) => *value != 0,
        Value::UInt64(value) => *value != 0,
        Value::Float(value) => *value != 0.0,
        Value::BigInt(value) => value != "0",
        Value::DateTime(_) => true,
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => match values.as_slice() {
            [] => false,
            [value] => truth(value),
            _ => true,
        },
        Value::Record(_) | Value::Object(_) | Value::ErrorRecord(_) | Value::Block(_) => true,
    }
}

fn integer(value: &Value) -> Result<i64, EngineError> {
    value
        .as_integer()
        .ok_or_else(|| EngineError::new("this operation requires an integer in the native subset"))
}

pub(crate) fn arithmetic(
    left: Value,
    operator: BinaryOp,
    right: Value,
) -> Result<Value, EngineError> {
    match (left, right) {
        (Value::UInt64(left), Value::UInt64(right)) => {
            let value = if operator == BinaryOp::Add {
                left.checked_add(right)
            } else {
                left.checked_sub(right)
            };
            Ok(value.map(Value::UInt64).unwrap_or_else(|| {
                Value::Float(if operator == BinaryOp::Add {
                    left as f64 + right as f64
                } else {
                    left as f64 - right as f64
                })
            }))
        }
        (Value::UInt64(left), right @ (Value::Int32(_) | Value::Int(_))) => {
            let right = right.as_integer().unwrap();
            if right < 0 {
                return Err(EngineError::new(
                    "negative signed/unsigned arithmetic requires the unsupported Decimal domain",
                ));
            }
            arithmetic(Value::UInt64(left), operator, Value::UInt64(right as u64))
        }
        (left @ (Value::Int32(_) | Value::Int(_)), Value::UInt64(right)) => {
            let left = left.as_integer().unwrap();
            if left < 0 {
                return Err(EngineError::new(
                    "negative signed/unsigned arithmetic requires the unsupported Decimal domain",
                ));
            }
            arithmetic(Value::UInt64(left as u64), operator, Value::UInt64(right))
        }
        (Value::Int32(left), Value::Int32(right)) => {
            let value = if operator == BinaryOp::Add {
                left.checked_add(right)
            } else {
                left.checked_sub(right)
            };
            Ok(value.map(Value::Int32).unwrap_or_else(|| {
                Value::Float(if operator == BinaryOp::Add {
                    f64::from(left) + f64::from(right)
                } else {
                    f64::from(left) - f64::from(right)
                })
            }))
        }
        (Value::Int32(left), Value::Int(right)) => {
            arithmetic(Value::Int(i64::from(left)), operator, Value::Int(right))
        }
        (Value::Int(left), Value::Int32(right)) => {
            arithmetic(Value::Int(left), operator, Value::Int(i64::from(right)))
        }
        (
            left @ Value::Float(_),
            right @ (Value::Int32(_) | Value::Int(_) | Value::UInt64(_) | Value::Float(_)),
        )
        | (left @ (Value::Int32(_) | Value::Int(_) | Value::UInt64(_)), right @ Value::Float(_)) => {
            let left = measure_number(&left)?;
            let right = measure_number(&right)?;
            let value = if operator == BinaryOp::Add {
                left + right
            } else {
                left - right
            };
            if !value.is_finite() {
                return Err(EngineError::new("finite Double arithmetic limit exceeded"));
            }
            Ok(Value::Float(value))
        }
        (Value::Int(left), Value::Int(right)) => {
            let value = if operator == BinaryOp::Add {
                left.checked_add(right)
            } else {
                left.checked_sub(right)
            };
            value
                .map(Value::Int)
                .ok_or_else(|| EngineError::new("integer overflow"))
        }
        (Value::String(mut left), right) if operator == BinaryOp::Add => {
            left.push_str(&right.text()?);
            Ok(Value::String(left))
        }
        (Value::Array(mut left), right) if operator == BinaryOp::Add => {
            left.extend(enumerate(right));
            Ok(Value::Array(left))
        }
        _ => Err(EngineError::new("unsupported arithmetic operand types")),
    }
}

pub(crate) fn member(value: &Value, name: &str) -> Result<Value, EngineError> {
    if let Some(value) = crate::intrinsics::json::adapted_scalar_property(value, name) {
        return Ok(value);
    }
    match (value, name.to_ascii_lowercase().as_str()) {
        (Value::Object(object), "count") if object.kind == ObjectKind::OrderedHashtable => {
            i32::try_from(object.fields.len())
                .map(Value::Int32)
                .map_err(|_| EngineError::new("dictionary is too long"))
        }
        (Value::Object(object), "keys" | "values")
            if object.kind == ObjectKind::OrderedHashtable =>
        {
            let Some(ObjectDisplay::Json { property_order }) = &object.display else {
                return Err(EngineError::new("ordered dictionary requires key order"));
            };
            Ok(Value::Array(
                property_order
                    .iter()
                    .map(|key| {
                        if name.eq_ignore_ascii_case("keys") {
                            Value::String(key.clone())
                        } else {
                            object.fields[key].clone()
                        }
                    })
                    .collect(),
            ))
        }
        (Value::Object(object), "count") if object.kind == ObjectKind::RegexCaptures => {
            i32::try_from(object.fields.len())
                .map(Value::Int32)
                .map_err(|_| EngineError::new("capture map is too long"))
        }
        (Value::Array(values), "count" | "length") => i32::try_from(values.len())
            .map(Value::Int32)
            .map_err(|_| EngineError::new("array is too long")),
        (Value::Record(fields), "count") => i32::try_from(fields.len())
            .map(Value::Int32)
            .map_err(|_| EngineError::new("hashtable is too long")),
        (Value::Record(_), "length")
        | (Value::Object(_), "count" | "length")
        | (Value::ErrorRecord(_), "count" | "length")
        | (
            Value::Bool(_)
            | Value::Int32(_)
            | Value::Int(_)
            | Value::UInt64(_)
            | Value::Float(_)
            | Value::BigInt(_)
            | Value::DateTime(_),
            "count" | "length",
        )
        | (Value::String(_), "count") => Ok(Value::Int32(1)),
        (Value::String(value), "length") => i32::try_from(value.encode_utf16().count())
            .map(Value::Int32)
            .map_err(|_| EngineError::new("string is too long")),
        (Value::Null | Value::NoOutput, "count") => Ok(Value::Int32(0)),
        (Value::Object(object), "isreadonly" | "isfixedsize" | "issynchronized")
            if object.kind == ObjectKind::OrderedHashtable =>
        {
            Ok(Value::Bool(false))
        }
        (Value::Record(_) | Value::Object(_), _)
        | (
            Value::Null
            | Value::NoOutput
            | Value::Bool(_)
            | Value::Int32(_)
            | Value::Int(_)
            | Value::UInt64(_)
            | Value::Float(_)
            | Value::BigInt(_)
            | Value::String(_)
            | Value::DateTime(_),
            _,
        ) => Ok(Value::Null),
        _ => Err(EngineError::new(format!("unsupported property: {name}"))),
    }
}

pub(crate) fn property_names(args: &BoundArgs) -> Result<Vec<String>, EngineError> {
    if args.get("property").is_some() && !args.positional.is_empty() {
        return Err(EngineError::new("Property specified twice"));
    }
    let Some(value) = args.get("property").or_else(|| args.positional.first()) else {
        return Ok(Vec::new());
    };
    let values = match value {
        Value::Array(values) => values.as_slice(),
        Value::NoOutput => &[],
        value => std::slice::from_ref(value),
    };
    values
        .iter()
        .map(|value| {
            let Value::String(name) = value else {
                return Err(EngineError::new("property must be a string"));
            };
            if name.is_empty() || name.contains(['*', '?', '[']) {
                return Err(EngineError::new("wildcard properties are unsupported"));
            }
            Ok(name.clone())
        })
        .collect()
}

pub(crate) fn ordering_properties(
    args: &BoundArgs,
    input: &[Value],
) -> Result<Vec<String>, EngineError> {
    let defaults = input
        .iter()
        .find(|value| !matches!(value, Value::Null | Value::NoOutput))
        .map(Value::type_defaults)
        .unwrap_or_else(|| Value::Null.type_defaults());
    ordering_properties_for_type(args, defaults)
}

pub(crate) fn ordering_properties_for_type(
    args: &BoundArgs,
    defaults: &TypeDefaults,
) -> Result<Vec<String>, EngineError> {
    let properties = property_names(args)?;
    if args.get("property").is_some() || !args.positional.is_empty() {
        return Ok(properties);
    }
    Ok(defaults
        .default_key_property_set
        .unwrap_or(&[])
        .iter()
        .map(|name| (*name).to_owned())
        .collect())
}

fn ordered_values(
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
) -> Result<Vec<Value>, EngineError> {
    #[derive(PartialEq, Eq, PartialOrd, Ord)]
    enum Key {
        Null,
        Integer(i64),
        Float(u64),
        Boolean(bool),
        Text(Vec<u8>),
    }
    let properties = ordering_properties(args, input)?;
    let rows = input
        .iter()
        .filter(|value| !matches!(value, Value::Null | Value::NoOutput))
        .collect::<Vec<_>>();
    let key_count = rows.len().saturating_mul(properties.len().max(1));
    if key_count > context.limits.max_values {
        return Err(EngineError::new("sort key count limit exceeded"));
    }
    let mut retained = key_count
        .saturating_mul(std::mem::size_of::<Key>())
        .saturating_add(
            rows.len()
                .saturating_mul(std::mem::size_of::<Vec<Key>>() + std::mem::size_of::<usize>()),
        );
    if retained > context.limits.max_output_bytes {
        return Err(EngineError::new("sort key byte limit exceeded"));
    }
    let mut keys: Vec<Vec<Key>> = (0..rows.len()).map(|_| Vec::new()).collect();
    for column in 0..properties.len().max(1) {
        let values = rows
            .iter()
            .map(|row| match properties.get(column) {
                Some(property) => adapted_membership_property(row, property),
                None => match row.type_defaults().comparison {
                    DefaultComparison::Primitive => Ok((*row).clone()),
                    DefaultComparison::StringConversion => ps_string(row).map(Value::String),
                    DefaultComparison::Unsupported => Err(EngineError::new(
                        "this type has no qualified default ordering; specify a property",
                    )),
                },
            })
            .collect::<Result<Vec<_>, _>>()?;
        let floating = values.iter().any(|value| matches!(value, Value::Float(_)));
        let float_key = |value: f64| {
            let bits = if value == 0.0 { 0.0 } else { value }.to_bits();
            Key::Float(if bits >> 63 == 0 {
                bits ^ (1u64 << 63)
            } else {
                !bits
            })
        };
        let mut kind = None;
        let mut texts = Vec::new();
        for value in &values {
            context.check_cancelled()?;
            let next = match value {
                Value::Null | Value::NoOutput => continue,
                Value::Int32(_) => 0,
                Value::UInt64(number)
                    if i64::try_from(*number).is_ok() && (!floating || *number <= 1u64 << 53) =>
                {
                    0
                }
                Value::Int(number) if !floating || number.unsigned_abs() <= 1u64 << 53 => 0,
                Value::Float(number) if number.is_finite() => 0,
                Value::Bool(_) => 1,
                Value::String(text) => {
                    texts.push(text.clone());
                    2
                }
                _ => return Err(EngineError::new("sort keys must be primitive scalars")),
            };
            if kind.replace(next).is_some_and(|kind| kind != next) {
                return Err(EngineError::new(
                    "sort keys must have homogeneous types per property",
                ));
            }
        }
        let text_keys = if texts.is_empty() {
            Vec::new()
        } else {
            crate::intrinsics::filesystem::ordering_keys(&texts, context)?
        };
        retained = text_keys.iter().try_fold(retained, |used, key| {
            used.checked_add(key.len())
                .filter(|used| *used <= context.limits.max_output_bytes)
                .ok_or_else(|| EngineError::new("sort key byte limit exceeded"))
        })?;
        let mut text_keys = text_keys.into_iter();
        for (row, value) in values.into_iter().enumerate() {
            keys[row].push(match value {
                Value::Null | Value::NoOutput => Key::Null,
                Value::Int32(value) if floating => float_key(f64::from(value)),
                Value::Int32(value) => Key::Integer(i64::from(value)),
                Value::UInt64(value) if floating => float_key(value as f64),
                Value::UInt64(value) => Key::Integer(value as i64),
                Value::Int(value) if floating => float_key(value as f64),
                Value::Int(value) => Key::Integer(value),
                Value::Float(value) => float_key(value),
                Value::Bool(value) => Key::Boolean(value),
                Value::String(_) => Key::Text(text_keys.next().expect("one key per text")),
                _ => unreachable!(),
            });
        }
    }
    let mut indices = (0..rows.len()).collect::<Vec<_>>();
    indices.sort_by(|left, right| {
        let order = keys[*left].cmp(&keys[*right]);
        if args.flag("descending") {
            order.reverse()
        } else {
            order
        }
    });
    if !args.flag("stable")
        && !args.flag("unique")
        && indices
            .windows(2)
            .any(|pair| keys[pair[0]] == keys[pair[1]] && rows[pair[0]] != rows[pair[1]])
    {
        return Err(EngineError::new(
            "observable equal property keys require -Stable or -Unique",
        ));
    }
    if args.flag("unique") {
        indices.dedup_by(|right, left| keys[*right] == keys[*left]);
    }
    context.check_cancelled()?;
    Ok(indices
        .into_iter()
        .map(|index| rows[index].clone())
        .collect())
}

pub(crate) fn prove_transform(
    name: &str,
    args: &BoundArgs,
    input: &[Value],
    context: &Context,
    locals: &BTreeMap<String, Value>,
) -> Result<Vec<Value>, EngineError> {
    let mut context = context.clone();
    let mut output = CapturedOutput::default();
    let output_session = crate::formatter::OutputSession::new(&context);
    let mut evaluator = Evaluator {
        context: &mut context,
        output: &mut output,
        output_session,
        locals: locals.clone(),
        success: true,
        last_exit: None,
        steps: 0,
        depth: 0,
        block_depth: 0,
        values: 0,
        value_bytes: 0,
        retained_revision: 0,
    };
    let (result, flow) = evaluator.transform(name, args, input)?;
    if !result.errors.is_empty()
        || !result.error_records.is_empty()
        || !matches!(flow, Flow::Next)
        || !output.stdout.is_empty()
        || !output.stderr.is_empty()
    {
        return Err(EngineError::new(
            "transform proof requires diagnostic-free pure output",
        ));
    }
    Ok(result.values)
}

fn scalar_order(left: &Value, right: &Value, sensitive: bool) -> Result<Ordering, EngineError> {
    match (left, right) {
        (Value::Int32(left), right) => {
            scalar_order(&Value::Int(i64::from(*left)), right, sensitive)
        }
        (left, Value::Int32(right)) => {
            scalar_order(left, &Value::Int(i64::from(*right)), sensitive)
        }
        (Value::UInt64(left), right) => scalar_order(
            &Value::Int(
                i64::try_from(*left)
                    .map_err(|_| EngineError::new("unsigned comparison range exceeded"))?,
            ),
            right,
            sensitive,
        ),
        (left, Value::UInt64(right)) => scalar_order(
            left,
            &Value::Int(
                i64::try_from(*right)
                    .map_err(|_| EngineError::new("unsigned comparison range exceeded"))?,
            ),
            sensitive,
        ),
        (Value::Null, Value::Int(right)) => Ok(0.cmp(right)),
        (Value::Int(left), Value::Null) => Ok(left.cmp(&0)),
        (Value::Null, Value::Float(right)) if right.is_finite() => {
            Ok(0.0f64.partial_cmp(right).unwrap())
        }
        (Value::Float(left), Value::Null) if left.is_finite() => {
            Ok(left.partial_cmp(&0.0).unwrap())
        }
        (Value::Null | Value::NoOutput, Value::Null | Value::NoOutput) => Ok(Ordering::Equal),
        (Value::Null | Value::NoOutput, _) => Ok(Ordering::Less),
        (_, Value::Null | Value::NoOutput) => Ok(Ordering::Greater),
        (Value::Int(left), Value::Int(right)) => Ok(left.cmp(right)),
        (Value::Float(left), right) if left.is_finite() => left
            .partial_cmp(&measure_number(right)?)
            .ok_or_else(|| EngineError::new("finite numeric comparison required")),
        (Value::Int(left), Value::Float(right))
            if left.unsigned_abs() <= 1u64 << 53 && right.is_finite() =>
        {
            (*left as f64)
                .partial_cmp(right)
                .ok_or_else(|| EngineError::new("finite numeric comparison required"))
        }
        (Value::Int(left), Value::Bool(right)) => Ok(left.cmp(&i64::from(*right))),
        (Value::Int(left), Value::String(right)) => integral_text(right)?
            .map(|right| left.cmp(&right))
            .ok_or_else(|| {
                EngineError::new(
                    "relational numeric string conversion is not supported for this value",
                )
            }),
        (Value::Bool(left), right) => Ok(left.cmp(&truth(right))),
        (Value::String(left), right) => {
            let right = primitive_text(right)?;
            if !left.bytes().all(|byte| byte.is_ascii_alphanumeric())
                || !right.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                return Err(EngineError::new("string ordering requires the proven ASCII alphanumeric invariant-culture domain"));
            }
            let primary = left
                .bytes()
                .map(|byte| byte.to_ascii_lowercase())
                .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()));
            if !sensitive || primary != Ordering::Equal {
                return Ok(primary);
            }
            // Invariant collation uses lowercase-before-uppercase tertiary
            // weights, not the ordinal order of ASCII code points.
            Ok(left
                .bytes()
                .map(|byte| byte.is_ascii_uppercase())
                .cmp(right.bytes().map(|byte| byte.is_ascii_uppercase())))
        }
        _ => Err(EngineError::new("unsupported comparison operand types")),
    }
}

fn scalar_comparison(left: &Value, operator: BinaryOp, right: &Value) -> Result<bool, EngineError> {
    let sensitive = matches!(
        operator,
        BinaryOp::CEq
            | BinaryOp::CNe
            | BinaryOp::CGt
            | BinaryOp::CGe
            | BinaryOp::CLt
            | BinaryOp::CLe
    );
    if matches!(
        operator,
        BinaryOp::Eq | BinaryOp::Ne | BinaryOp::CEq | BinaryOp::CNe
    ) {
        let equal = membership_equal(left, right, sensitive)?;
        return Ok(if matches!(operator, BinaryOp::Ne | BinaryOp::CNe) {
            !equal
        } else {
            equal
        });
    }
    let order = scalar_order(left, right, sensitive)?;
    Ok(match operator {
        BinaryOp::Gt | BinaryOp::CGt => order == Ordering::Greater,
        BinaryOp::Ge | BinaryOp::CGe => order != Ordering::Less,
        BinaryOp::Lt | BinaryOp::CLt => order == Ordering::Less,
        BinaryOp::Le | BinaryOp::CLe => order != Ordering::Greater,
        _ => return Err(EngineError::new("not a comparison operator")),
    })
}

pub(crate) fn comparison(
    left: &Value,
    operator: BinaryOp,
    right: &Value,
) -> Result<Value, EngineError> {
    if !matches!(
        operator,
        BinaryOp::Eq
            | BinaryOp::Ne
            | BinaryOp::Gt
            | BinaryOp::Ge
            | BinaryOp::Lt
            | BinaryOp::Le
            | BinaryOp::CEq
            | BinaryOp::CNe
            | BinaryOp::CGt
            | BinaryOp::CGe
            | BinaryOp::CLt
            | BinaryOp::CLe
    ) {
        return Err(EngineError::new("not a comparison operator"));
    }
    membership_scalar(right)?;
    match left {
        Value::Array(values) => {
            for value in values {
                membership_scalar(value)?;
            }
            let mut selected = Vec::new();
            for value in values {
                if scalar_comparison(value, operator, right)? {
                    selected.push(value.clone());
                }
            }
            Ok(Value::Array(selected))
        }
        left => {
            membership_scalar(left)?;
            scalar_comparison(left, operator, right).map(Value::Bool)
        }
    }
}

pub(crate) fn comparison_operator(
    left: &Value,
    operator: BinaryOp,
    right: &Value,
) -> Result<Value, EngineError> {
    comparison(left, operator, right)
}

pub(crate) fn size(value: &Value, depth: usize) -> Result<(usize, usize), EngineError> {
    if depth == 0 {
        return Err(EngineError::new("value depth limit exceeded"));
    }
    let mut count = 1usize;
    let mut bytes = std::mem::size_of::<Value>();
    let mut add = |value: &Value| -> Result<(), EngineError> {
        let (next_count, next_bytes) = size(value, depth - 1)?;
        count = count
            .checked_add(next_count)
            .ok_or_else(|| EngineError::new("value size overflow"))?;
        bytes = bytes
            .checked_add(next_bytes)
            .ok_or_else(|| EngineError::new("value size overflow"))?;
        Ok(())
    };
    match value {
        Value::String(text) | Value::BigInt(text) => {
            bytes = bytes
                .checked_add(text.len())
                .ok_or_else(|| EngineError::new("value size overflow"))?
        }
        Value::Array(values) => {
            for value in values {
                add(value)?;
            }
        }
        Value::ErrorRecord(error) => {
            bytes = bytes
                .checked_add(error.heap_bytes())
                .ok_or_else(|| EngineError::new("error record size overflow"))?;
        }
        Value::Record(fields) | Value::Object(NativeObject { fields, .. }) => {
            for value in fields.values() {
                add(value)?;
            }
            for key in fields.keys() {
                bytes = bytes
                    .checked_add(key.len())
                    .ok_or_else(|| EngineError::new("value size overflow"))?;
            }
        }
        Value::Block(script) => {
            let (next_count, next_bytes) = script_size(script, depth - 1)?;
            count = count
                .checked_add(next_count)
                .ok_or_else(|| EngineError::new("value size overflow"))?;
            bytes = bytes
                .checked_add(next_bytes)
                .ok_or_else(|| EngineError::new("value size overflow"))?;
        }
        _ => {}
    }
    if let Value::Object(NativeObject {
        display: Some(display),
        ..
    }) = value
    {
        bytes = bytes
            .checked_add(display.heap_bytes())
            .ok_or_else(|| EngineError::new("display size overflow"))?;
    }
    Ok((count, bytes))
}

fn add_size(total: &mut (usize, usize), next: (usize, usize)) -> Result<(), EngineError> {
    total.0 = total
        .0
        .checked_add(next.0)
        .ok_or_else(|| EngineError::new("value size overflow"))?;
    total.1 = total
        .1
        .checked_add(next.1)
        .ok_or_else(|| EngineError::new("value size overflow"))?;
    Ok(())
}

fn expression_size(expression: &Expr, depth: usize) -> Result<(usize, usize), EngineError> {
    if depth == 0 {
        return Err(EngineError::new("value depth limit exceeded"));
    }
    let mut total = (1, std::mem::size_of::<Expr>());
    match expression {
        Expr::StaticMember(ty, name) => add_size(&mut total, (0, ty.len() + name.len()))?,
        Expr::Call(target, arguments) => {
            add_size(&mut total, expression_size(target, depth - 1)?)?;
            for argument in arguments {
                add_size(&mut total, expression_size(argument, depth - 1)?)?;
            }
        }
        Expr::Literal(value) => add_size(&mut total, size(value, depth - 1)?)?,
        Expr::Variable(Variable::Local(name) | Variable::Env(name)) => {
            add_size(&mut total, (0, name.len()))?
        }
        Expr::Array(expressions) => {
            for expression in expressions {
                add_size(&mut total, expression_size(expression, depth - 1)?)?;
            }
        }
        Expr::Hashtable(fields) => {
            for (name, expression) in fields {
                add_size(&mut total, (0, name.len()))?;
                add_size(&mut total, expression_size(expression, depth - 1)?)?;
            }
        }
        Expr::Member(expression, name) => {
            add_size(&mut total, (0, name.len()))?;
            add_size(&mut total, expression_size(expression, depth - 1)?)?;
        }
        Expr::Unary(_, expression) => {
            add_size(&mut total, expression_size(expression, depth - 1)?)?
        }
        Expr::Index(left, right) | Expr::Binary(left, _, right) => {
            add_size(&mut total, expression_size(left, depth - 1)?)?;
            add_size(&mut total, expression_size(right, depth - 1)?)?;
        }
        Expr::Interpolated(parts) => {
            for part in parts {
                match part {
                    StringPart::Text(text) => add_size(&mut total, (1, text.len()))?,
                    StringPart::Expression(expression) => {
                        add_size(&mut total, expression_size(expression, depth - 1)?)?
                    }
                }
            }
        }
        Expr::Subexpression(script) | Expr::Collect(script) | Expr::Block(script) => {
            add_size(&mut total, script_size(script, depth - 1)?)?
        }
    }
    Ok(total)
}

fn pipeline_size(pipeline: &Pipeline, depth: usize) -> Result<(usize, usize), EngineError> {
    if depth == 0 {
        return Err(EngineError::new("value depth limit exceeded"));
    }
    let mut total = (1, std::mem::size_of::<Pipeline>());
    for stage in &pipeline.stages {
        add_size(&mut total, (1, std::mem::size_of::<Stage>()))?;
        match stage {
            Stage::Expression(expression) => {
                add_size(&mut total, expression_size(expression, depth - 1)?)?
            }
            Stage::Block(script) => add_size(&mut total, script_size(script, depth - 1)?)?,
            Stage::ScriptFile { path, body, .. } => {
                add_size(&mut total, (0, path.as_os_str().len().saturating_mul(2)))?;
                add_size(&mut total, script_size(body, depth - 1)?)?;
            }
            Stage::Invoke { target, arguments } => {
                add_size(&mut total, expression_size(target, depth - 1)?)?;
                for argument in arguments {
                    add_size(&mut total, (1, std::mem::size_of::<Argument>()))?;
                    if let Argument::Named(name, _) = argument {
                        add_size(&mut total, (0, name.len()))?;
                    }
                    if let Argument::Positional(value) | Argument::Named(_, Some(value)) = argument
                    {
                        add_size(&mut total, expression_size(value, depth - 1)?)?;
                    }
                }
            }
            Stage::Command(command) => {
                add_size(&mut total, (0, command.name.len()))?;
                for argument in &command.arguments {
                    add_size(&mut total, (1, std::mem::size_of::<Argument>()))?;
                    match argument {
                        Argument::Positional(expression) => {
                            add_size(&mut total, expression_size(expression, depth - 1)?)?
                        }
                        Argument::Named(name, expression) => {
                            add_size(&mut total, (0, name.len()))?;
                            if let Some(expression) = expression {
                                add_size(&mut total, expression_size(expression, depth - 1)?)?;
                            }
                        }
                    }
                }
            }
        }
    }
    for redirection in &pipeline.redirections {
        add_size(&mut total, (1, std::mem::size_of::<Redirection>()))?;
        if let RedirectTarget::File(expression) = &redirection.target {
            add_size(&mut total, expression_size(expression, depth - 1)?)?;
        }
    }
    Ok(total)
}

pub(crate) fn script_size(script: &Script, depth: usize) -> Result<(usize, usize), EngineError> {
    if depth == 0 {
        return Err(EngineError::new("value depth limit exceeded"));
    }
    let mut total = (1, std::mem::size_of::<Script>());
    for statement in &script.statements {
        add_size(&mut total, (1, std::mem::size_of::<Statement>()))?;
        match statement {
            Statement::SetMember { target, value } => {
                add_size(&mut total, expression_size(target, depth - 1)?)?;
                add_size(&mut total, expression_size(value, depth - 1)?)?;
            }
            Statement::Function {
                name,
                parameters,
                body,
            } => {
                add_size(&mut total, (0, name.len()))?;
                for (name, value) in parameters {
                    add_size(&mut total, (0, name.len()))?;
                    if let Some(value) = value {
                        add_size(&mut total, expression_size(value, depth - 1)?)?;
                    }
                }
                add_size(&mut total, script_size(body, depth - 1)?)?;
            }
            Statement::Loop {
                initial,
                condition,
                body,
                repeat,
                ..
            } => {
                add_size(&mut total, script_size(initial, depth - 1)?)?;
                add_size(&mut total, expression_size(condition, depth - 1)?)?;
                add_size(&mut total, script_size(body, depth - 1)?)?;
                add_size(&mut total, script_size(repeat, depth - 1)?)?;
            }
            Statement::Break | Statement::Continue => {}
            Statement::Pipeline(pipeline) => {
                add_size(&mut total, pipeline_size(pipeline, depth - 1)?)?
            }
            Statement::Assignment { target, value, .. } => {
                let (Variable::Local(name) | Variable::Env(name)) = target;
                add_size(&mut total, (0, name.len()))?;
                add_size(&mut total, script_size(value, depth - 1)?)?;
            }
            Statement::If {
                branches,
                otherwise,
            } => {
                for (condition, body) in branches {
                    add_size(&mut total, expression_size(condition, depth - 1)?)?;
                    add_size(&mut total, script_size(body, depth - 1)?)?;
                }
                add_size(&mut total, script_size(otherwise, depth - 1)?)?;
            }
            Statement::Foreach {
                variable,
                iterable,
                body,
            } => {
                add_size(&mut total, (0, variable.len()))?;
                add_size(&mut total, expression_size(iterable, depth - 1)?)?;
                add_size(&mut total, script_size(body, depth - 1)?)?;
            }
            Statement::Return(Some(pipeline)) => {
                add_size(&mut total, pipeline_size(pipeline, depth - 1)?)?
            }
            Statement::Exit(Some(expression)) => {
                add_size(&mut total, expression_size(expression, depth - 1)?)?
            }
            Statement::Return(None) | Statement::Exit(None) => {}
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_defaults_resolve_declared_keys_before_object_conversion_and_not_display_columns() {
        static KEYS: TypeDefaults = TypeDefaults {
            default_key_property_set: Some(&["Rank", "Name"]),
            comparison: DefaultComparison::Unsupported,
        };
        let make = |name: &str, rank| {
            let mut object = NativeObject::new(
                ObjectKind::Selected,
                BTreeMap::from([
                    ("Name".into(), Value::String(name.into())),
                    ("Rank".into(), Value::Int32(rank)),
                ]),
            )
            .with_display(ObjectDisplay::Selected {
                property_order: vec!["Name".into()],
            });
            object.type_defaults = Some(&KEYS);
            Value::Object(object)
        };
        let input = [Value::Null, make("A", 2), make("Z", 1), make("B", 2)];
        let context = Context::current().unwrap();
        let args = BoundArgs {
            named: BTreeMap::from([("stable".into(), Value::Bool(true))]),
            ..Default::default()
        };
        let sorted = ordered_values(&args, &input, &context).unwrap();
        let names = |values: &[Value]| {
            values
                .iter()
                .map(|value| value.property("Name").unwrap().text().unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(&sorted), ["Z", "A", "B"]);
        let mut explicit = args.clone();
        explicit
            .named
            .insert("property".into(), Value::String("Name".into()));
        assert_eq!(
            names(&ordered_values(&explicit, &input, &context).unwrap()),
            ["A", "B", "Z"]
        );
        let mut descending = args.clone();
        descending
            .named
            .insert("descending".into(), Value::Bool(true));
        assert_eq!(
            names(&ordered_values(&descending, &input, &context).unwrap()),
            ["B", "A", "Z"]
        );
        let script = Script {
            statements: vec![Statement::Pipeline(Pipeline {
                stages: vec![
                    Stage::Expression(Expr::Literal(Value::Array(input.to_vec()))),
                    Stage::Command(Command {
                        name: "sort-object".into(),
                        arguments: vec![Argument::Named("stable".into(), None)],
                    }),
                    Stage::Command(Command {
                        name: "select-object".into(),
                        arguments: vec![Argument::Named(
                            "expandproperty".into(),
                            Some(Expr::Literal(Value::String("Name".into()))),
                        )],
                    }),
                ],
                redirections: Vec::new(),
            })],
        };
        crate::frontend::validate(&script, &context).unwrap();
        let mut output = CapturedOutput::default();
        execute(&script, &mut context.clone(), &mut output).unwrap();
        assert_eq!(output.stdout, b"Z\r\nA\r\nB\r\n");
        let sum = BoundArgs {
            named: BTreeMap::from([("sum".into(), Value::Bool(true))]),
            ..Default::default()
        };
        assert!(
            prove_transform("measure-object", &sum, &input, &context, &BTreeMap::new()).is_err(),
            "Measure-Object must not borrow ordering's DefaultKeyPropertySet"
        );
        let mut first = make("Z", 1);
        if let Value::Object(object) = &mut first {
            static FIRST: TypeDefaults = TypeDefaults {
                default_key_property_set: Some(&["Name"]),
                comparison: DefaultComparison::Unsupported,
            };
            object.type_defaults = Some(&FIRST);
        }
        assert_eq!(
            names(&ordered_values(&args, &[first, make("A", 2)], &context).unwrap()),
            ["A", "Z"]
        );
    }

    #[test]
    fn type_defaults_use_type_specific_fallbacks_without_inventing_a_name_property() {
        let make = |name: &str, value: &str| {
            Value::Object(NativeObject::new(
                ObjectKind::Environment,
                BTreeMap::from([
                    ("Name".into(), Value::String(name.into())),
                    ("Value".into(), Value::String(value.into())),
                ]),
            ))
        };
        let entry = make("NPWSH_A", "last");
        assert_eq!(ps_string(&entry).unwrap(), "[NPWSH_A, last]");
        assert!(entry.type_defaults().default_key_property_set.is_none());
        let context = Context::current().unwrap();
        let args = BoundArgs::default();
        let sorted = ordered_values(&args, &[make("NPWSH_Z", "first"), entry], &context).unwrap();
        assert_eq!(
            sorted[0].property("Name").unwrap().text().unwrap(),
            "NPWSH_A"
        );
        let unqualified = Value::Object(NativeObject::new(
            ObjectKind::Selected,
            BTreeMap::from([("Name".into(), Value::String("a".into()))]),
        ));
        assert!(ordered_values(&args, &[unqualified], &context).is_err());
    }
    use std::ops::{Deref, DerefMut};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct FixtureRoot(std::path::PathBuf);

    impl FixtureRoot {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let parent = std::env::temp_dir();
            let nonce = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            for _ in 0..32 {
                let path = parent.join(format!(
                    "native-pwsh-eval-{}-{nonce}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed),
                ));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("cannot create owned evaluator fixture: {error}"),
                }
            }
            panic!("cannot allocate a unique evaluator fixture");
        }
    }

    impl Drop for FixtureRoot {
        fn drop(&mut self) {
            if let Err(error) = std::fs::remove_dir_all(&self.0) {
                if std::thread::panicking() {
                    eprintln!(
                        "cannot clean owned evaluator fixture {}: {error}",
                        self.0.display()
                    );
                } else {
                    panic!(
                        "cannot clean owned evaluator fixture {}: {error}",
                        self.0.display()
                    );
                }
            }
        }
    }

    struct TestContext {
        context: Context,
        _fixture: FixtureRoot,
    }

    impl Deref for TestContext {
        type Target = Context;
        fn deref(&self) -> &Context {
            &self.context
        }
    }

    impl DerefMut for TestContext {
        fn deref_mut(&mut self) -> &mut Context {
            &mut self.context
        }
    }

    fn literal(value: Value) -> Expr {
        Expr::Literal(value)
    }
    fn int(value: i64) -> Expr {
        literal(Value::Int(value))
    }
    fn string(value: &str) -> Expr {
        literal(Value::String(value.into()))
    }
    fn local(value: &str) -> Expr {
        Expr::Variable(Variable::Local(value.into()))
    }
    fn pipeline(stages: Vec<Stage>) -> Pipeline {
        Pipeline {
            stages,
            redirections: Vec::new(),
        }
    }
    fn expression(value: Expr) -> Statement {
        Statement::Pipeline(pipeline(vec![Stage::Expression(value)]))
    }
    fn script(statements: Vec<Statement>) -> Script {
        Script { statements }
    }
    fn command(name: &str, arguments: Vec<Argument>) -> Stage {
        Stage::Command(Command {
            name: name.into(),
            arguments,
        })
    }
    fn positional(value: Expr) -> Argument {
        Argument::Positional(value)
    }
    fn named(name: &str, value: Expr) -> Argument {
        Argument::Named(name.into(), Some(value))
    }
    fn set(name: &str, value: Expr) -> Statement {
        Statement::Assignment {
            target: Variable::Local(name.into()),
            op: AssignOp::Set,
            value: script(vec![expression(value)]),
        }
    }
    fn context() -> TestContext {
        let fixture = FixtureRoot::new();
        let context = Context::from_snapshot(fixture.0.clone(), BTreeMap::new());
        TestContext {
            context,
            _fixture: fixture,
        }
    }
    fn run(statements: Vec<Statement>) -> (Completion, String, String) {
        let mut output = CapturedOutput::default();
        let completion = execute(&script(statements), &mut context(), &mut output).unwrap();
        let normalize = |bytes| String::from_utf8(bytes).unwrap().replace("\r\n", "\n");
        (
            completion,
            normalize(output.stdout),
            normalize(output.stderr),
        )
    }

    #[test]
    fn locals_compound_assignment_branch_and_foreach_share_scope() {
        let (_, stdout, _) = run(vec![
            set("Total", int(1)),
            Statement::Foreach {
                variable: "i".into(),
                iterable: Expr::Array(vec![int(2), int(3)]),
                body: script(vec![Statement::Assignment {
                    target: Variable::Local("TOTAL".into()),
                    op: AssignOp::Add,
                    value: script(vec![expression(local("I"))]),
                }]),
            },
            Statement::If {
                branches: vec![(
                    Expr::Binary(Box::new(local("total")), BinaryOp::Eq, Box::new(int(6))),
                    script(vec![expression(local("total"))]),
                )],
                otherwise: script(vec![expression(string("wrong"))]),
            },
        ]);
        assert_eq!(stdout, "6\n");
    }

    #[test]
    fn environment_changes_are_overlay_only_and_null_deletes() {
        let name = "NATIVE_PWSH_EVAL_OVERLAY_TEST";
        let before = std::env::var_os(name);
        let mut context = context();
        let mut output = CapturedOutput::default();
        let assignment = |value| Statement::Assignment {
            target: Variable::Env(name.into()),
            op: AssignOp::Set,
            value: script(vec![expression(value)]),
        };
        execute(
            &script(vec![
                assignment(string("héllo")),
                expression(Expr::Variable(Variable::Env(name.into()))),
                assignment(literal(Value::Null)),
            ]),
            &mut context,
            &mut output,
        )
        .unwrap();
        assert!(context.env(name).is_none());
        assert_eq!(std::env::var_os(name), before);
        assert!(String::from_utf8(output.stdout).unwrap().contains("héllo"));
    }

    #[test]
    fn literal_block_has_child_scope_and_return_emits_before_leaving() {
        let (_, stdout, _) = run(vec![
            set("x", int(1)),
            Statement::Pipeline(pipeline(vec![Stage::Block(script(vec![
                set("x", int(2)),
                Statement::Return(Some(Box::new(pipeline(vec![Stage::Expression(local(
                    "x",
                ))])))),
                expression(string("unreachable")),
            ]))])),
            expression(local("X")),
        ]);
        assert_eq!(stdout, "2\n1\n");
    }

    #[test]
    fn foreach_process_block_uses_current_scope_and_restores_psitem() {
        let (_, stdout, _) = run(vec![
            set("_", string("saved")),
            set("sum", int(0)),
            Statement::Pipeline(pipeline(vec![
                Stage::Expression(Expr::Array(vec![int(1), int(2)])),
                command(
                    "%",
                    vec![positional(Expr::Block(script(vec![
                        Statement::Assignment {
                            target: Variable::Local("sum".into()),
                            op: AssignOp::Add,
                            value: script(vec![expression(local("PSItem"))]),
                        },
                        Statement::Return(Some(Box::new(pipeline(vec![Stage::Expression(
                            local("_"),
                        )])))),
                        expression(string("unreachable")),
                    ])))],
                ),
            ])),
            expression(local("sum")),
            expression(local("psitem")),
        ]);
        assert_eq!(stdout, "1\n2\n3\nsaved\n");
    }

    #[test]
    fn where_projection_stable_sort_and_first_preserve_pipeline_objects() {
        let record = |name: &str, rank| {
            Expr::Hashtable(vec![
                ("Name".into(), string(name)),
                ("Rank".into(), int(rank)),
            ])
        };
        let (_, stdout, _) = run(vec![Statement::Pipeline(pipeline(vec![
            Stage::Expression(Expr::Array(vec![
                record("first", 2),
                record("second", 2),
                record("skip", 0),
            ])),
            command(
                "where-object",
                vec![positional(Expr::Block(script(vec![expression(
                    Expr::Binary(
                        Box::new(Expr::Member(Box::new(local("_")), "rank".into())),
                        BinaryOp::Gt,
                        Box::new(int(0)),
                    ),
                )])))],
            ),
            command(
                "sort-object",
                vec![
                    Argument::Named("stable".into(), None),
                    named("property", string("Rank")),
                    Argument::Named("descending".into(), None),
                ],
            ),
            command(
                "select-object",
                vec![
                    named("first", int(1)),
                    named("expandproperty", string("Name")),
                ],
            ),
        ]))]);
        assert_eq!(stdout, "first\n");
    }

    #[test]
    fn measure_sum_and_plain_projection_are_records_not_fake_text() {
        let (_, stdout, _) = run(vec![Statement::Pipeline(pipeline(vec![
            Stage::Expression(Expr::Array(vec![int(2), int(5)])),
            command("measure-object", vec![Argument::Named("sum".into(), None)]),
            command("select-object", vec![positional(string("Sum"))]),
            command(
                "select-object",
                vec![named("expandproperty", string("sum"))],
            ),
        ]))]);
        assert_eq!(stdout, "7\n");
    }

    #[test]
    fn binding_consumes_value_parameter_but_not_switch_argument() {
        let (_, stdout, _) = run(vec![Statement::Pipeline(pipeline(vec![
            command(
                "write-output",
                vec![
                    Argument::Named("inputobject".into(), None),
                    positional(Expr::Array(vec![int(1), int(2)])),
                    Argument::Named("noenumerate".into(), None),
                ],
            ),
            command("measure-object", Vec::new()),
            command(
                "select-object",
                vec![named("expandproperty", string("Count"))],
            ),
        ]))]);
        assert_eq!(stdout, "1\n");
    }

    #[test]
    fn null_no_output_and_empty_array_have_distinct_pipeline_counts() {
        let measure = |value| {
            Statement::Pipeline(pipeline(vec![
                Stage::Expression(literal(value)),
                command("measure-object", Vec::new()),
                command(
                    "select-object",
                    vec![named("expandproperty", string("Count"))],
                ),
            ]))
        };
        let (_, stdout, _) = run(vec![
            measure(Value::Null),
            measure(Value::NoOutput),
            measure(Value::Array(Vec::new())),
        ]);
        assert_eq!(stdout, "0\n0\n0\n");
        assert_ne!(collapse(Vec::new()), Value::Null);
        assert_eq!(enumerate(Value::Null), vec![Value::Null]);
    }

    #[test]
    fn interpolation_collect_index_and_short_circuit_are_evaluated() {
        let (_, stdout, _) = run(vec![
            set(
                "items",
                Expr::Collect(script(vec![expression(int(3)), expression(int(4))])),
            ),
            expression(Expr::Interpolated(vec![
                StringPart::Text("last=".into()),
                StringPart::Expression(Expr::Index(Box::new(local("items")), Box::new(int(-1)))),
            ])),
            expression(Expr::Binary(
                Box::new(literal(Value::Bool(false))),
                BinaryOp::And,
                Box::new(Expr::Unary(UnaryOp::Negate, Box::new(int(i64::MIN)))),
            )),
        ]);
        assert_eq!(stdout, "last=4\nFalse\n");
    }

    #[test]
    fn error_actions_set_status_without_inventing_output() {
        for action in ["SilentlyContinue", "Ignore"] {
            let (completion, stdout, stderr) =
                run(vec![Statement::Pipeline(pipeline(vec![command(
                    "write-error",
                    vec![
                        positional(string("message")),
                        named("erroraction", string(action)),
                    ],
                )]))]);
            assert!(!completion.success);
            assert_eq!(completion.exit_code, 1);
            assert!(stdout.is_empty());
            assert!(stderr.is_empty());
        }
        let (_, stdout, stderr) = run(vec![
            Statement::Pipeline(pipeline(vec![command(
                "write-error",
                vec![positional(string("message"))],
            )])),
            expression(local("?")),
        ]);
        assert_eq!(stdout, "False\n");
        assert!(stderr.contains("message"));
        let mut output = CapturedOutput::default();
        let stopped = execute(
            &script(vec![
                Statement::Pipeline(pipeline(vec![command(
                    "write-error",
                    vec![
                        positional(string("stop")),
                        named("erroraction", string("Stop")),
                    ],
                )])),
                expression(string("unreachable")),
            ]),
            &mut context(),
            &mut output,
        )
        .unwrap();
        assert_eq!(stopped.exit_code, 1);
        assert!(!stopped.success);
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8(output.stderr).unwrap().contains("stop"));
    }

    #[test]
    fn explicit_exit_is_not_overwritten_and_default_native_status_is_null() {
        let (completion, stdout, _) = run(vec![
            expression(Expr::Binary(
                Box::new(local("LASTEXITCODE")),
                BinaryOp::Eq,
                Box::new(local("null")),
            )),
            Statement::Exit(Some(int(23))),
            expression(string("unreachable")),
        ]);
        assert_eq!(completion.exit_code, 23);
        assert_eq!(stdout, "True\n");
    }

    #[cfg(windows)]
    #[test]
    fn native_failure_sets_last_exit_but_clean_command_exit_is_one() {
        let executable = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe")
            .to_string_lossy()
            .into_owned();
        let native = || {
            Statement::Pipeline(pipeline(vec![command(
                &executable,
                vec![
                    positional(string("/d")),
                    positional(string("/c")),
                    positional(string("exit")),
                    positional(string("7")),
                ],
            )]))
        };
        let (completion, stdout, _) = run(vec![native()]);
        assert_eq!(completion.exit_code, 1);
        assert!(!completion.success);
        assert!(stdout.is_empty());
        let (completion, stdout, _) = run(vec![
            native(),
            expression(local("LASTEXITCODE")),
            Statement::Exit(Some(local("LASTEXITCODE"))),
        ]);
        assert_eq!(completion.exit_code, 7);
        assert_eq!(stdout, "7\n");
    }

    #[test]
    fn statements_emit_before_a_later_runtime_failure() {
        let mut output = CapturedOutput::default();
        let result = execute(
            &script(vec![
                expression(string("already emitted")),
                expression(Expr::Binary(
                    Box::new(int(i64::MAX)),
                    BinaryOp::Add,
                    Box::new(int(1)),
                )),
            ]),
            &mut context(),
            &mut output,
        );
        assert!(result.unwrap_err().message.contains("overflow"));
        assert!(String::from_utf8(output.stdout)
            .unwrap()
            .contains("already emitted"));
    }

    #[test]
    fn limits_and_cancellation_fail_explicitly() {
        for limit in ["steps", "values", "bytes", "depth"] {
            let mut context = context();
            match limit {
                "steps" => context.limits.max_steps = 0,
                "values" => context.limits.max_values = 0,
                "bytes" => context.limits.max_output_bytes = 0,
                _ => context.limits.max_depth = 0,
            }
            assert!(execute(
                &script(vec![expression(int(1))]),
                &mut context,
                &mut CapturedOutput::default()
            )
            .is_err());
        }
        let mut context = context();
        context
            .cancelled
            .store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(execute(
            &Script::default(),
            &mut context,
            &mut CapturedOutput::default()
        )
        .unwrap_err()
        .message
        .contains("cancelled"));
    }

    #[test]
    fn unsupported_coercion_and_sort_fail_instead_of_guessing() {
        for stages in [
            vec![Stage::Expression(Expr::Binary(
                Box::new(int(1)),
                BinaryOp::Add,
                Box::new(string("2")),
            ))],
            vec![
                Stage::Expression(Expr::Array(vec![int(1), string("x")])),
                command("sort-object", Vec::new()),
            ],
        ] {
            assert!(execute(
                &script(vec![Statement::Pipeline(pipeline(stages))]),
                &mut context(),
                &mut CapturedOutput::default()
            )
            .is_err());
        }
    }

    #[test]
    fn redirection_open_failure_precedes_block_effects() {
        let mut context = context();
        let parent = "missing-parent";
        assert!(!context.cwd.join(parent).exists());
        let mut statement = pipeline(vec![Stage::Block(script(vec![Statement::Assignment {
            target: Variable::Env("NATIVE_EVAL_MUST_NOT_CHANGE".into()),
            op: AssignOp::Set,
            value: script(vec![expression(string("changed"))]),
        }]))]);
        statement.redirections.push(Redirection {
            stream: 1,
            append: false,
            target: RedirectTarget::File(string(
                std::path::Path::new(parent)
                    .join("out.txt")
                    .to_str()
                    .unwrap(),
            )),
        });
        assert!(execute(
            &script(vec![Statement::Pipeline(statement)]),
            &mut context,
            &mut CapturedOutput::default()
        )
        .is_err());
        assert!(context.env("NATIVE_EVAL_MUST_NOT_CHANGE").is_none());
    }

    #[test]
    fn stop_error_bypasses_command_redirection_after_opening_destination() {
        let mut context = context();
        let filename = "stopped-error.txt";
        let path = context.cwd.join(filename);
        assert!(!path.exists());
        let mut statement = pipeline(vec![command(
            "write-error",
            vec![
                positional(string("stopped once")),
                named("erroraction", string("Stop")),
            ],
        )]);
        statement.redirections.push(Redirection {
            stream: 2,
            append: false,
            target: RedirectTarget::File(string(filename)),
        });
        let mut output = CapturedOutput::default();
        let completion = execute(
            &script(vec![
                Statement::Pipeline(statement),
                expression(string("unreachable")),
            ]),
            &mut context,
            &mut output,
        )
        .unwrap();
        assert_eq!(completion.exit_code, 1);
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("stopped once"));
        assert_eq!(
            std::fs::read_to_string(path).unwrap().replace("\r\n", "\n"),
            ""
        );
    }

    fn evaluator<'a>(context: &'a mut Context, output: &'a mut dyn Output) -> Evaluator<'a> {
        let output_session = crate::formatter::OutputSession::new(context);
        Evaluator {
            context,
            output,
            output_session,
            locals: BTreeMap::new(),
            success: true,
            last_exit: None,
            steps: 0,
            depth: 0,
            block_depth: 0,
            values: 0,
            value_bytes: 0,
            retained_revision: 0,
        }
    }

    #[cfg(windows)]
    #[test]
    fn filesystem_stream_reclaims_transients_but_not_callback_retained_objects() {
        let mut context = context();
        context.shell_filesystem_streaming = true;
        for directory in 0..16 {
            let path = context.cwd.join(format!("directory-{directory:02}"));
            std::fs::create_dir(&path).unwrap();
            for file in 0..4 {
                std::fs::write(path.join(format!("file-{file}.txt")), b"x").unwrap();
            }
        }
        context.limits.max_output_bytes = 64 * 1024;
        // Exercise the runtime ownership boundary even though the frontend
        // currently rejects binding-mutating callbacks for a separate reason.
        let script =
            crate::frontend::parse("$kept=@(); gci -recurse | ForEach-Object { $kept += $_ }")
                .unwrap();
        let mut state = ExecutionState::default();
        let mut output = CapturedOutput::default();
        let error = execute_stateful(&script, &mut context, &mut output, &mut state).unwrap_err();
        assert!(error.message.contains("byte limit"), "{error}");
        let Value::Array(kept) = &state.locals["kept"] else {
            panic!()
        };
        assert!(!kept.is_empty() && kept.len() < 80);
        assert!(output.stdout.is_empty());
        assert!(!state.success);
    }

    #[cfg(windows)]
    #[test]
    fn filesystem_stream_retention_cache_tracks_environment_assignment_and_provider_writes() {
        let payload = "x".repeat(1000);
        for update in [
            format!("$env:NATIVE_RETAINED += '{payload}'"),
            format!(
                "Set-Item -LiteralPath Env:NATIVE_RETAINED -Value ($env:NATIVE_RETAINED + '{payload}')"
            ),
        ] {
            let mut context = context();
            context.shell_filesystem_streaming = true;
            for directory in 0..16 {
                let path = context.cwd.join(format!("directory-{directory:02}"));
                std::fs::create_dir(&path).unwrap();
                for file in 0..4 {
                    std::fs::write(path.join(format!("file-{file}.txt")), b"x").unwrap();
                }
            }
            context.set_env("NATIVE_RETAINED", Some("".into()));
            context.limits.max_output_bytes = 64 * 1024;
            let script =
                crate::frontend::parse(&format!("gci -recurse | ForEach-Object {{ {update} }}"))
                    .unwrap();
            let error = execute(&script, &mut context, &mut CapturedOutput::default()).unwrap_err();
            assert!(error.message.contains("byte limit"), "{error}");
            let retained = context.env("NATIVE_RETAINED").unwrap().len();
            assert!(retained > 0 && retained < 20_000, "{retained}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn filesystem_stream_retention_cache_keeps_implicit_regex_captures() {
        let mut context = context();
        context.shell_filesystem_streaming = true;
        let path = context.cwd.join("child");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("file.txt"), b"x").unwrap();
        let script = crate::frontend::parse(
            "gci -recurse | ForEach-Object { $_.Name -match '(child|file)' }",
        )
        .unwrap();
        let mut state = ExecutionState::default();
        execute_stateful(
            &script,
            &mut context,
            &mut CapturedOutput::default(),
            &mut state,
        )
        .unwrap();
        let Value::Object(captures) = &state.locals["matches"] else {
            panic!()
        };
        assert_eq!(captures.fields["0"], Value::String("file".into()));
        assert_eq!(captures.fields["1"], Value::String("file".into()));
    }

    #[test]
    #[cfg(windows)]
    fn shell_streaming_never_reclaims_callback_owned_value_counts() {
        let mut context = context();
        context.shell_filesystem_streaming = true;
        context.limits.max_values = 100;
        for directory in 0..8 {
            let path = context.cwd.join(format!("d{directory}"));
            std::fs::create_dir(&path).unwrap();
            for file in 0..8 {
                std::fs::write(path.join(format!("f{file}.txt")), b"x").unwrap();
            }
        }
        let script =
            crate::frontend::parse("$kept=@(); gci -recurse | ForEach-Object { $kept += $_ }")
                .unwrap();
        let mut state = ExecutionState::default();
        let error = execute_stateful(
            &script,
            &mut context,
            &mut CapturedOutput::default(),
            &mut state,
        )
        .unwrap_err();
        assert!(error.message.contains("value limit"), "{error}");
        let Value::Array(kept) = &state.locals["kept"] else {
            panic!()
        };
        assert!(!kept.is_empty() && kept.len() < 72);
    }

    #[test]
    #[cfg(windows)]
    fn shell_streaming_does_not_reset_native_api_heap_ownership() {
        let mut context = context();
        context.shell_filesystem_streaming = true;
        context.limits.max_values = 32;
        for directory in 0..8 {
            let path = context.cwd.join(format!("d{directory}"));
            std::fs::create_dir(&path).unwrap();
            for file in 0..8 {
                std::fs::write(path.join(format!("f{file}.txt")), b"x").unwrap();
            }
        }
        let script = crate::frontend::parse(
            "gci -recurse | ForEach-Object { $discard = [System.Diagnostics.ProcessStartInfo]::new() }",
        ).unwrap();
        let error = execute(&script, &mut context, &mut CapturedOutput::default()).unwrap_err();
        assert!(error.message.contains("native API object limit"), "{error}");
    }

    #[test]
    fn clone_budget_checks_nested_payloads_and_block_ast_before_copying() {
        let payload = "x".repeat(256 * 1024);
        for value in [
            Value::String(payload.clone()),
            Value::Array(vec![Value::String(payload.clone())]),
            Value::Record(BTreeMap::from([(
                "data".into(),
                Value::String(payload.clone()),
            )])),
            Value::Object(NativeObject::new(
                ObjectKind::Selected,
                BTreeMap::from([("data".into(), Value::String(payload.clone()))]),
            )),
            Value::Object(
                NativeObject::new(ObjectKind::Match, BTreeMap::new()).with_display(
                    ObjectDisplay::Match {
                        pattern: payload.clone(),
                        is_file: false,
                    },
                ),
            ),
            Value::Object(
                NativeObject::new(ObjectKind::Selected, BTreeMap::new()).with_display(
                    ObjectDisplay::Selected {
                        property_order: vec![payload.clone()],
                    },
                ),
            ),
            Value::ErrorRecord(NativeErrorRecord::new("Write-Error", payload.clone())),
            Value::Block(script(vec![expression(literal(Value::String(
                payload.clone(),
            )))])),
        ] {
            let mut context = context();
            context.limits.max_values = 100_000;
            context.limits.max_output_bytes = 128 * 1024;
            let mut output = CapturedOutput::default();
            let mut evaluator = evaluator(&mut context, &mut output);
            assert!(evaluator
                .clone_value(&value)
                .unwrap_err()
                .message
                .contains("buffer byte limit"));
            assert_eq!(evaluator.value_bytes, 0);
            assert!(evaluator.locals.is_empty());
        }
    }

    #[test]
    fn streamed_pipeline_fails_cumulative_budget_after_emitting_a_bounded_prefix() {
        let mut context = context();
        context.limits.max_values = 100_000;
        context.limits.max_output_bytes = 2 * 1024 * 1024;
        let payload = literal(Value::Record(BTreeMap::from([(
            "data".into(),
            Value::String("x".repeat(256 * 1024)),
        )])));
        let source = script(vec![Statement::Pipeline(pipeline(vec![
            Stage::Expression(Expr::Array((0..128).map(int).collect())),
            command(
                "foreach-object",
                vec![positional(Expr::Block(script(vec![expression(payload)])))],
            ),
        ]))]);
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        assert!(evaluator
            .script(&source, false)
            .err()
            .unwrap()
            .message
            .contains("buffer byte limit"));
        assert!(evaluator.values < 1000);
        assert!(evaluator.value_bytes <= evaluator.context.limits.max_output_bytes);
        assert!(!output.stdout.is_empty());
    }

    #[test]
    fn string_addition_reserves_combined_payload_before_growing_string() {
        let mut context = context();
        context.limits.max_output_bytes = 256 * 1024;
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let error = evaluator
            .arithmetic(
                Value::String("a".repeat(128 * 1024)),
                BinaryOp::Add,
                Value::String("b".repeat(128 * 1024)),
            )
            .unwrap_err();
        assert!(error.message.contains("buffer byte limit"));
        assert_eq!(evaluator.value_bytes, 0);
    }

    #[test]
    fn projection_reserves_repeated_large_property_names_during_accumulation() {
        let mut context = context();
        context.limits.max_output_bytes = 1024 * 1024;
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let args = BoundArgs {
            positional: vec![Value::String("x".repeat(128 * 1024))],
            named: BTreeMap::new(),
        };
        let input = vec![Value::Record(BTreeMap::new()); 128];
        let error = evaluator
            .transform("select-object", &args, &input)
            .err()
            .unwrap();
        assert!(error.message.contains("buffer byte limit"));
        assert!(evaluator.value_bytes <= evaluator.context.limits.max_output_bytes);
    }

    #[test]
    fn direct_assignment_preserves_singleton_and_empty_array_identity() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        evaluator
            .script(
                &script(vec![
                    set("singleton", Expr::Array(vec![int(1)])),
                    set("empty", Expr::Array(Vec::new())),
                    set("copy", local("singleton")),
                    set("collected", Expr::Collect(script(vec![expression(int(2))]))),
                    Statement::Assignment {
                        target: Variable::Local("captured".into()),
                        op: AssignOp::Set,
                        value: script(vec![Statement::Pipeline(pipeline(vec![command(
                            "write-output",
                            vec![positional(Expr::Array(vec![int(3)]))],
                        )]))]),
                    },
                ]),
                false,
            )
            .unwrap();
        assert_eq!(
            evaluator.locals.get("singleton"),
            Some(&Value::Array(vec![Value::Int(1)]))
        );
        assert_eq!(
            evaluator.locals.get("empty"),
            Some(&Value::Array(Vec::new()))
        );
        assert_eq!(
            evaluator.locals.get("copy"),
            Some(&Value::Array(vec![Value::Int(1)]))
        );
        assert_eq!(
            evaluator.locals.get("collected"),
            Some(&Value::Array(vec![Value::Int(2)]))
        );
        assert_eq!(evaluator.locals.get("captured"), Some(&Value::Int(3)));
    }

    #[test]
    fn filesystem_object_singleton_adapters_are_not_hashtable_field_counts() {
        let directory = Value::Object(NativeObject::new(
            ObjectKind::FileSystem,
            BTreeMap::from([
                ("Name".into(), Value::String("directory".into())),
                ("FullName".into(), Value::String("directory".into())),
                ("PSIsContainer".into(), Value::Bool(true)),
            ]),
        ));
        let file = Value::Object(NativeObject::new(
            ObjectKind::FileSystem,
            BTreeMap::from([
                ("Name".into(), Value::String("file".into())),
                ("Length".into(), Value::Int(17)),
            ]),
        ));
        let (_, stdout, _) = run(vec![
            set("directory", literal(directory)),
            set("file", literal(file)),
            expression(Expr::Member(Box::new(local("directory")), "Length".into())),
            expression(Expr::Member(Box::new(local("directory")), "Count".into())),
            expression(Expr::Member(Box::new(local("file")), "Length".into())),
            expression(Expr::Member(Box::new(local("file")), "Count".into())),
        ]);
        assert_eq!(stdout, "1\n1\n17\n1\n");
    }

    #[test]
    fn measure_and_selected_are_typed_objects_with_data_field_precedence() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let (measured, _) = evaluator
            .transform(
                "measure-object",
                &BoundArgs::default(),
                &[Value::Int(1), Value::Int(2)],
            )
            .unwrap();
        let [Value::Object(measured)] = measured.values.as_slice() else {
            panic!("expected Measure object")
        };
        assert_eq!(measured.kind, ObjectKind::Measure);
        assert_eq!(measured.fields.get("Count"), Some(&Value::Int32(2)));
        let args = BoundArgs {
            positional: vec![Value::Array(vec![
                Value::String("Count".into()),
                Value::String("Sum".into()),
            ])],
            named: BTreeMap::new(),
        };
        let (selected, _) = evaluator
            .transform("select-object", &args, &[Value::Object(measured.clone())])
            .unwrap();
        let [Value::Object(selected)] = selected.values.as_slice() else {
            panic!("expected Selected object")
        };
        assert_eq!(selected.kind, ObjectKind::Selected);
        assert_eq!(
            evaluator
                .property(&Value::Object(selected.clone()), "Count")
                .unwrap(),
            Value::Int32(2)
        );
        assert_eq!(
            evaluator
                .property(&Value::Object(selected.clone()), "Length")
                .unwrap(),
            Value::Int32(1)
        );
    }

    #[test]
    fn hashtable_length_is_singleton_and_indexing_does_not_use_adapters() {
        let (_, stdout, _) = run(vec![
            set(
                "table",
                Expr::Hashtable(vec![("a".into(), int(1)), ("b".into(), int(2))]),
            ),
            expression(Expr::Member(Box::new(local("table")), "Length".into())),
            expression(Expr::Member(Box::new(local("table")), "Count".into())),
            expression(Expr::Binary(
                Box::new(Expr::Index(
                    Box::new(local("table")),
                    Box::new(string("Count")),
                )),
                BinaryOp::Eq,
                Box::new(local("null")),
            )),
            set(
                "explicit",
                Expr::Hashtable(vec![("Length".into(), int(8)), ("Count".into(), int(9))]),
            ),
            expression(Expr::Member(Box::new(local("explicit")), "length".into())),
            expression(Expr::Member(Box::new(local("explicit")), "count".into())),
        ]);
        assert_eq!(stdout, "1\n2\nTrue\n8\n9\n");
    }

    fn write_error(action: &str) -> Statement {
        Statement::Pipeline(pipeline(vec![command(
            "write-error",
            vec![
                positional(string("boom")),
                named("erroraction", string(action)),
            ],
        )]))
    }

    #[test]
    fn error_action_matrix_preserves_continuation_last_exit_and_explicit_exit() {
        for action in ["Continue", "SilentlyContinue", "Ignore", "Stop"] {
            let stop = action == "Stop";
            let visible = matches!(action, "Continue" | "Stop");
            let (completion, stdout, stderr) = run(vec![write_error(action)]);
            assert_eq!(
                completion,
                Completion {
                    exit_code: 1,
                    success: false
                },
                "{action}"
            );
            assert!(stdout.is_empty());
            assert_eq!(!stderr.is_empty(), visible, "{action}");

            let (completion, stdout, _) = run(vec![write_error(action), expression(local("?"))]);
            assert_eq!(stdout, if stop { "" } else { "False\n" }, "{action}");
            assert_eq!(completion.exit_code, if stop { 1 } else { 0 }, "{action}");

            let (completion, stdout, _) = run(vec![
                set("LASTEXITCODE", int(7)),
                write_error(action),
                expression(local("LASTEXITCODE")),
            ]);
            assert_eq!(stdout, if stop { "" } else { "7\n" }, "{action}");
            assert_eq!(completion.exit_code, if stop { 1 } else { 0 }, "{action}");

            for code in [0, 23] {
                let (completion, stdout, _) = run(vec![
                    write_error(action),
                    Statement::Exit(Some(int(code))),
                    expression(string("unreachable")),
                ]);
                assert!(stdout.is_empty());
                assert_eq!(
                    completion.exit_code,
                    if stop { 1 } else { code as i32 },
                    "{action}"
                );
                assert_eq!(completion.success, !stop && code == 0, "{action}");
            }
        }
    }

    #[test]
    fn nonterminating_callback_errors_do_not_poison_invoking_command_status() {
        for action in ["Continue", "SilentlyContinue", "Ignore"] {
            for name in ["foreach-object", "where-object"] {
                let (_, stdout, stderr) = run(vec![
                    Statement::Pipeline(pipeline(vec![
                        Stage::Expression(int(1)),
                        command(
                            name,
                            vec![positional(Expr::Block(script(vec![write_error(action)])))],
                        ),
                    ])),
                    expression(local("?")),
                ]);
                assert_eq!(stdout, "True\n", "{name} {action}");
                assert_eq!(!stderr.is_empty(), action == "Continue");
            }
            let (_, stdout, _) = run(vec![
                Statement::Pipeline(pipeline(vec![Stage::Block(script(vec![write_error(
                    action,
                )]))])),
                expression(local("?")),
            ]);
            assert_eq!(stdout, "True\n", "{action}");
        }
    }

    #[test]
    fn direct_pipeline_error_and_empty_control_flow_preserve_failure_status() {
        let (_, stdout, _) = run(vec![
            Statement::Pipeline(pipeline(vec![
                command("write-error", vec![positional(string("boom"))]),
                command("write-output", Vec::new()),
            ])),
            expression(local("?")),
        ]);
        assert_eq!(stdout, "False\n");
        for trailing in [
            Statement::If {
                branches: vec![(literal(Value::Bool(false)), Script::default())],
                otherwise: Script::default(),
            },
            Statement::Foreach {
                variable: "unused".into(),
                iterable: Expr::Array(Vec::new()),
                body: Script::default(),
            },
            Statement::Return(None),
        ] {
            let (completion, stdout, _) = run(vec![write_error("Ignore"), trailing]);
            assert_eq!(completion.exit_code, 1);
            assert!(stdout.is_empty());
        }
    }

    #[test]
    fn terminating_callback_error_stops_outer_script_and_keeps_prior_output() {
        let (completion, stdout, stderr) = run(vec![
            Statement::Pipeline(pipeline(vec![
                Stage::Expression(int(1)),
                command(
                    "foreach-object",
                    vec![positional(Expr::Block(script(vec![
                        expression(string("before")),
                        write_error("Stop"),
                        expression(string("unreachable")),
                    ])))],
                ),
            ])),
            expression(string("also unreachable")),
        ]);
        assert_eq!(completion.exit_code, 1);
        assert_eq!(stdout, "before\n");
        assert_eq!(stderr.matches("boom").count(), 1);
    }

    #[test]
    fn select_metadata_keeps_requested_property_order_without_changing_fields() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let args = BoundArgs {
            positional: vec![Value::Array(vec![
                Value::String("Second".into()),
                Value::String("First".into()),
            ])],
            named: BTreeMap::new(),
        };
        let input = Value::Record(BTreeMap::from([
            ("First".into(), Value::Int(1)),
            ("Second".into(), Value::Int(2)),
        ]));
        let (selected, _) = evaluator
            .transform("select-object", &args, &[input])
            .unwrap();
        let [Value::Object(selected)] = selected.values.as_slice() else {
            panic!("expected Selected object")
        };
        assert_eq!(
            selected.display,
            Some(ObjectDisplay::Selected {
                property_order: vec!["Second".into(), "First".into()],
            })
        );
        assert_eq!(
            selected
                .fields
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["First", "Second"]
        );
    }

    #[cfg(windows)]
    #[test]
    fn one_output_session_spans_statements_and_foreach_without_repeating_headers() {
        let row = || {
            Statement::Pipeline(pipeline(vec![
                Stage::Expression(Expr::Hashtable(vec![
                    ("First".into(), local("i")),
                    ("Second".into(), int(7)),
                ])),
                command(
                    "select-object",
                    vec![positional(Expr::Array(vec![
                        string("Second"),
                        string("First"),
                    ]))],
                ),
            ]))
        };
        let (_, stdout, _) = run(vec![
            set("i", int(1)),
            row(),
            Statement::Foreach {
                variable: "i".into(),
                iterable: Expr::Array(vec![int(2), int(3)]),
                body: script(vec![row()]),
            },
        ]);
        assert_eq!(stdout.matches("Second").count(), 1, "{stdout:?}");
        assert_eq!(stdout.matches("First").count(), 1, "{stdout:?}");
        assert!(stdout.find("Second").unwrap() < stdout.find("First").unwrap());
        assert!(stdout.contains('1') && stdout.contains('2') && stdout.contains('3'));
    }

    #[cfg(windows)]
    #[test]
    fn buffered_object_output_flushes_even_when_a_later_statement_fails() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let error = execute(
            &script(vec![
                Statement::Pipeline(pipeline(vec![
                    Stage::Expression(Expr::Hashtable(vec![(
                        "Name".into(),
                        string("prior object"),
                    )])),
                    command("select-object", vec![positional(string("Name"))]),
                ])),
                expression(Expr::Binary(
                    Box::new(int(i64::MAX)),
                    BinaryOp::Add,
                    Box::new(int(1)),
                )),
            ]),
            &mut context,
            &mut output,
        )
        .unwrap_err();
        assert!(error.message.contains("overflow"));
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("Name"), "{stdout:?}");
        assert!(stdout.contains("prior object"), "{stdout:?}");
    }

    #[test]
    fn write_error_uses_startup_profile_and_prefixes_multiline_message_once() {
        for ansi in [false, true] {
            let mut context = context();
            context.rendering.ansi = ansi;
            context.set_env("NO_COLOR", if ansi { Some("1".into()) } else { None });
            let mut output = CapturedOutput::default();
            let completion = execute(
                &script(vec![Statement::Pipeline(pipeline(vec![command(
                    "write-error",
                    vec![positional(string("line1\nline2"))],
                )]))]),
                &mut context,
                &mut output,
            )
            .unwrap();
            assert_eq!(completion.exit_code, 1);
            let stderr = String::from_utf8(output.stderr)
                .unwrap()
                .replace("\r\n", "\n");
            let expected = if ansi {
                "\x1b[31;1mWrite-Error: \x1b[31;1mline1\nline2\x1b[0m\n"
            } else {
                "Write-Error: line1\nline2\n"
            };
            assert_eq!(stderr, expected);
        }
    }

    #[test]
    fn last_exit_explicit_assignment_uses_literal_block_scope_but_callback_caller_scope() {
        let (_, stdout, _) = run(vec![
            set("LASTEXITCODE", int(3)),
            Statement::Pipeline(pipeline(vec![Stage::Block(script(vec![
                set("LASTEXITCODE", int(7)),
                expression(local("LASTEXITCODE")),
            ]))])),
            expression(local("LASTEXITCODE")),
            Statement::Pipeline(pipeline(vec![
                Stage::Expression(int(1)),
                command(
                    "foreach-object",
                    vec![positional(Expr::Block(script(vec![set(
                        "LASTEXITCODE",
                        int(8),
                    )])))],
                ),
            ])),
            expression(local("LASTEXITCODE")),
        ]);
        assert_eq!(stdout, "7\n3\n8\n");
    }

    fn captured_error(action: &str, target: RedirectTarget) -> Statement {
        let mut pipeline = pipeline(vec![command(
            "write-error",
            vec![
                positional(string("boom")),
                named("erroraction", string(action)),
            ],
        )]);
        pipeline.redirections.push(Redirection {
            stream: 2,
            append: false,
            target,
        });
        Statement::Assignment {
            target: Variable::Local("captured".into()),
            op: AssignOp::Set,
            value: script(vec![Statement::Pipeline(pipeline)]),
        }
    }

    #[test]
    fn write_error_produces_raw_structured_record_and_stop_routing_metadata() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let args = BoundArgs {
            positional: vec![Value::String("boom".into())],
            named: BTreeMap::new(),
        };
        let (continued, flow) = evaluator.transform("write-error", &args, &[]).unwrap();
        assert!(matches!(flow, Flow::Next));
        assert!(continued.errors.is_empty());
        assert_eq!(
            continued.error_records,
            vec![NativeErrorRecord::new("Write-Error", "boom")]
        );
        let args = BoundArgs {
            named: BTreeMap::from([("erroraction".into(), Value::String("Stop".into()))]),
            ..args
        };
        let (stopped, flow) = evaluator.transform("write-error", &args, &[]).unwrap();
        assert!(stopped.error_records.is_empty());
        let Flow::Stop(error) = flow else {
            panic!("expected host termination")
        };
        assert_eq!(error.command, "Write-Error");
        assert_eq!(error.message, "boom");
        assert!(error.host_terminating);
    }

    #[test]
    fn merged_error_capture_retains_record_but_interpolation_uses_raw_message() {
        let mut context = context();
        context.rendering.ansi = false;
        let mut output = CapturedOutput::default();
        let completion = execute(
            &script(vec![
                captured_error("Continue", RedirectTarget::Stream(1)),
                expression(local("?")),
                expression(Expr::Interpolated(vec![
                    StringPart::Text("message=".into()),
                    StringPart::Expression(local("captured")),
                ])),
                expression(local("captured")),
            ]),
            &mut context,
            &mut output,
        )
        .unwrap();
        assert_eq!(completion.exit_code, 0);
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .replace("\r\n", "\n"),
            "False\nmessage=boom\n"
        );
        assert_eq!(
            String::from_utf8(output.stderr)
                .unwrap()
                .replace("\r\n", "\n"),
            "Write-Error: boom\n"
        );
    }

    #[test]
    fn captured_discarded_error_keeps_failure_status_and_stop_never_merges() {
        let mut context = context();
        context.rendering.ansi = false;
        let mut output = CapturedOutput::default();
        execute(
            &script(vec![
                captured_error("Continue", RedirectTarget::Null),
                expression(local("?")),
                expression(Expr::Binary(
                    Box::new(local("captured")),
                    BinaryOp::Eq,
                    Box::new(local("null")),
                )),
            ]),
            &mut context,
            &mut output,
        )
        .unwrap();
        assert!(output.stderr.is_empty());
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .replace("\r\n", "\n"),
            "False\nTrue\n"
        );
        let mut output = CapturedOutput::default();
        let completion = execute(
            &script(vec![
                captured_error("Stop", RedirectTarget::Stream(1)),
                expression(string("unreachable")),
            ]),
            &mut context,
            &mut output,
        )
        .unwrap();
        assert_eq!(completion.exit_code, 1);
        assert!(output.stdout.is_empty());
        assert_eq!(
            String::from_utf8(output.stderr)
                .unwrap()
                .replace("\r\n", "\n"),
            "Write-Error: boom\n"
        );
    }

    fn filesystem_item(name: &str, length: Option<i64>) -> Value {
        let mut fields = BTreeMap::from([
            ("Name".into(), Value::String(name.into())),
            ("PSIsContainer".into(), Value::Bool(length.is_none())),
        ]);
        if let Some(length) = length {
            fields.insert("Length".into(), Value::Int(length));
        }
        Value::Object(NativeObject::new(ObjectKind::FileSystem, fields))
    }

    #[test]
    fn select_projection_does_not_invent_directory_length_or_count_properties() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let directory = filesystem_item("directory", None);
        assert_eq!(
            evaluator.property(&directory, "Length").unwrap(),
            Value::Int32(1)
        );
        assert_eq!(
            evaluator.property(&directory, "Count").unwrap(),
            Value::Int32(1)
        );
        let args = BoundArgs {
            positional: vec![Value::Array(vec![
                Value::String("Name".into()),
                Value::String("Length".into()),
                Value::String("Count".into()),
            ])],
            named: BTreeMap::new(),
        };
        let (selected, _) = evaluator
            .transform("select-object", &args, &[directory])
            .unwrap();
        let [Value::Object(selected)] = selected.values.as_slice() else {
            panic!("expected Selected object")
        };
        assert_eq!(
            selected.fields.get("Name"),
            Some(&Value::String("directory".into()))
        );
        assert_eq!(selected.fields.get("Length"), Some(&Value::Null));
        assert_eq!(selected.fields.get("Count"), Some(&Value::Null));
    }

    #[test]
    fn cmdlet_adapter_preserves_actual_array_string_and_hashtable_properties() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        for (value, length, count) in [
            (Value::Int(7), None, None),
            (Value::String("abc".into()), Some(Value::Int32(3)), None),
            (
                Value::Array(vec![Value::Int(1), Value::Int(2)]),
                Some(Value::Int32(2)),
                Some(Value::Int32(2)),
            ),
            (
                Value::Record(BTreeMap::from([("a".into(), Value::Int(1))])),
                None,
                Some(Value::Int32(1)),
            ),
            (
                Value::Record(BTreeMap::from([
                    ("Length".into(), Value::Int(8)),
                    ("Count".into(), Value::Int(9)),
                ])),
                Some(Value::Int(8)),
                Some(Value::Int(9)),
            ),
        ] {
            assert_eq!(
                evaluator.adapted_property(&value, "Length").unwrap(),
                length
            );
            assert_eq!(evaluator.adapted_property(&value, "Count").unwrap(), count);
        }
    }

    #[test]
    fn expand_missing_property_is_nonterminating_and_expanded_null_is_omitted() {
        let mut context = context();
        context.rendering.ansi = false;
        let mut output = CapturedOutput::default();
        let completion = execute(
            &script(vec![Statement::Pipeline(pipeline(vec![
                Stage::Expression(literal(Value::Array(vec![
                    filesystem_item("directory", None),
                    filesystem_item("file", Some(5)),
                    Value::Record(BTreeMap::from([("Length".into(), Value::Null)])),
                ]))),
                command(
                    "select-object",
                    vec![named("expandproperty", string("Length"))],
                ),
            ]))]),
            &mut context,
            &mut output,
        )
        .unwrap();
        assert_eq!(completion.exit_code, 1);
        assert_eq!(
            String::from_utf8(output.stdout)
                .unwrap()
                .replace("\r\n", "\n"),
            "5\n"
        );
        assert_eq!(
            String::from_utf8(output.stderr)
                .unwrap()
                .replace("\r\n", "\n"),
            "Select-Object: Property \"Length\" cannot be found.\n"
        );
    }

    #[test]
    fn measure_property_distinguishes_absent_properties_from_present_nulls() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let args = BoundArgs {
            positional: vec![Value::String("Length".into())],
            named: BTreeMap::from([("sum".into(), Value::Bool(true))]),
        };
        for input in [Vec::new(), vec![filesystem_item("directory", None)]] {
            let (measured, _) = evaluator
                .transform("measure-object", &args, &input)
                .unwrap();
            assert!(measured.values.is_empty());
        }
        let (measured, _) = evaluator
            .transform(
                "measure-object",
                &args,
                &[
                    filesystem_item("directory", None),
                    Value::Record(BTreeMap::from([("Length".into(), Value::Null)])),
                    filesystem_item("file", Some(2)),
                ],
            )
            .unwrap();
        let [Value::Object(measured)] = measured.values.as_slice() else {
            panic!("expected Measure object")
        };
        assert_eq!(measured.fields.get("Count"), Some(&Value::Int32(2)));
        assert_eq!(measured.fields.get("Sum"), Some(&Value::Float(2.0)));
    }

    #[test]
    fn sort_property_uses_missing_directory_length_as_null_not_synthetic_one() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let args = BoundArgs {
            positional: vec![Value::String("Length".into())],
            named: BTreeMap::new(),
        };
        let (sorted, _) = evaluator
            .transform(
                "sort-object",
                &args,
                &[
                    filesystem_item("file", Some(0)),
                    filesystem_item("directory", None),
                ],
            )
            .unwrap();
        assert_eq!(
            sorted.values[0].property("Name"),
            Some(&Value::String("directory".into()))
        );
        assert_eq!(
            sorted.values[1].property("Name"),
            Some(&Value::String("file".into()))
        );
    }

    #[test]
    fn membership_is_boolean_with_scalar_wrap_reversed_operands_and_nulls() {
        for (collection, needle, expected) in [
            (Value::Array(Vec::new()), Value::Null, false),
            (Value::Array(vec![Value::Int(1)]), Value::Int(1), true),
            (
                Value::Array(vec![Value::Int(1), Value::Int(2)]),
                Value::Int(2),
                true,
            ),
            (
                Value::Array(vec![Value::Int(1), Value::Int(2)]),
                Value::Int(3),
                false,
            ),
            (Value::Null, Value::Null, true),
            (Value::Null, Value::Int(0), false),
            (Value::Array(vec![Value::Null]), Value::Null, true),
            (Value::NoOutput, Value::Null, false),
            (Value::Array(vec![Value::NoOutput]), Value::Null, true),
            (
                Value::String("abcdef".into()),
                Value::String("bcd".into()),
                false,
            ),
            (
                Value::String("abc".into()),
                Value::String("a".into()),
                false,
            ),
            (
                Value::String("abc".into()),
                Value::String("abc".into()),
                true,
            ),
        ] {
            assert_eq!(
                membership(&collection, BinaryOp::Contains, &needle).unwrap(),
                expected
            );
            assert_eq!(
                membership(&collection, BinaryOp::NotContains, &needle).unwrap(),
                !expected
            );
            assert_eq!(
                membership(&needle, BinaryOp::In, &collection).unwrap(),
                expected
            );
            assert_eq!(
                membership(&needle, BinaryOp::NotIn, &collection).unwrap(),
                !expected
            );
        }
    }

    #[test]
    fn membership_uses_powershell_left_element_coercion_and_case_not_structural_equality() {
        for (left, right, expected) in [
            (Value::Int(1), Value::String("01".into()), true),
            (Value::String("01".into()), Value::Int(1), false),
            (Value::Int(0), Value::String(String::new()), true),
            (Value::Int(1), Value::String(" +1 ".into()), true),
            (Value::Int(1), Value::String("api".into()), false),
            (Value::Bool(true), Value::String("false".into()), true),
            (Value::Bool(false), Value::String(String::new()), true),
            (Value::Bool(false), Value::Int(0), true),
            (Value::Bool(true), Value::Int(-2), true),
            (Value::String("True".into()), Value::Bool(true), true),
        ] {
            assert_eq!(
                membership(&left, BinaryOp::Contains, &right).unwrap(),
                expected
            );
        }
        let upper = Value::String("API".into());
        let lower = Value::String("api".into());
        assert!(membership(&upper, BinaryOp::Contains, &lower).unwrap());
        assert!(!membership(&upper, BinaryOp::CContains, &lower).unwrap());
        assert!(membership(&upper, BinaryOp::CNotContains, &lower).unwrap());
        assert!(!membership(&lower, BinaryOp::CIn, &upper).unwrap());
        assert!(membership(&lower, BinaryOp::CNotIn, &upper).unwrap());
        for unsupported in [
            Value::Record(BTreeMap::new()),
            Value::Object(NativeObject::new(ObjectKind::Selected, BTreeMap::new())),
            Value::Array(Vec::new()),
        ] {
            assert!(membership(&unsupported, BinaryOp::Contains, &unsupported).is_err());
        }
        assert!(membership(
            &Value::Int(1),
            BinaryOp::Contains,
            &Value::String("1.0".into())
        )
        .is_err());
        assert!(membership(
            &Value::String("é".into()),
            BinaryOp::Contains,
            &Value::String("e\u{301}".into())
        )
        .is_err());
    }

    #[test]
    fn shared_membership_expressions_work_with_locals_properties_and_conjunctions() {
        let (_, stdout, _) = run(vec![
            set("tags", Expr::Array(vec![string("api"), string("cli")])),
            set(
                "item",
                Expr::Hashtable(vec![("Tags".into(), local("tags"))]),
            ),
            expression(Expr::Binary(
                Box::new(Expr::Member(Box::new(local("item")), "Tags".into())),
                BinaryOp::Contains,
                Box::new(string("API")),
            )),
            expression(Expr::Binary(
                Box::new(Expr::Binary(
                    Box::new(string("cli")),
                    BinaryOp::In,
                    Box::new(local("tags")),
                )),
                BinaryOp::And,
                Box::new(Expr::Binary(
                    Box::new(local("tags")),
                    BinaryOp::NotContains,
                    Box::new(string("web")),
                )),
            )),
            expression(Expr::Binary(
                Box::new(Expr::Array(Vec::new())),
                BinaryOp::NotContains,
                Box::new(local("null")),
            )),
        ]);
        assert_eq!(stdout, "True\nTrue\nTrue\n");
    }

    #[test]
    fn simplified_where_membership_binds_named_and_positional_property_and_value() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let input = [
            Value::Record(BTreeMap::from([(
                "Tags".into(),
                Value::Array(vec![Value::String("api".into())]),
            )])),
            Value::Record(BTreeMap::from([(
                "Tags".into(),
                Value::Array(vec![Value::String("web".into())]),
            )])),
        ];
        for args in [
            BoundArgs {
                positional: vec![Value::String("Tags".into()), Value::String("API".into())],
                named: BTreeMap::from([("contains".into(), Value::Bool(true))]),
            },
            BoundArgs {
                positional: Vec::new(),
                named: BTreeMap::from([
                    ("property".into(), Value::String("Tags".into())),
                    ("value".into(), Value::String("API".into())),
                    ("contains".into(), Value::Bool(true)),
                ]),
            },
            BoundArgs {
                positional: vec![Value::String("API".into())],
                named: BTreeMap::from([
                    ("property".into(), Value::String("Tags".into())),
                    ("contains".into(), Value::Bool(true)),
                ]),
            },
        ] {
            let (filtered, _) = evaluator.transform("where-object", &args, &input).unwrap();
            assert_eq!(filtered.values, vec![input[0].clone()]);
        }
        let absent = adapted_membership_property(&Value::Record(BTreeMap::new()), "Tags").unwrap();
        assert_eq!(absent, Value::Null);
        assert!(membership(&absent, BinaryOp::Contains, &Value::Null).unwrap());
        assert_eq!(
            adapted_membership_property(&input[0], "Length").unwrap(),
            Value::Null
        );
        let invalid = BoundArgs {
            positional: vec![Value::String("Tags".into()), Value::Null],
            named: BTreeMap::from([("contains".into(), Value::Bool(false))]),
        };
        assert!(where_filter(&invalid).is_err());
    }

    #[test]
    fn wildcard_matches_powershell_tokens_case_and_utf16_units_without_regex() {
        for (text, pattern, expected) in [
            ("abc", "a*", true),
            ("abc", "*a*", true),
            ("abc", "a?c", true),
            ("abc", "*b*", true),
            ("b", "[a-c]", true),
            ("d", "[a-c]", false),
            ("B", "[a-c]", true),
            ("x", "[!x]", true),
            ("!", "[!x]", true),
            ("^", "[^x]", true),
            ("*", "`*", true),
            ("?", "`?", true),
            ("[", "`[", true),
            ("]", "[]]", true),
            ("-", "[a`-c]", true),
            ("b", "[a`-c]", false),
            ("`", "``", true),
            ("", "`", true),
            ("`", "`", false),
            ("abc`", "abc`", true),
            ("😀", "?", false),
            ("😀", "??", true),
            ("资料", "??", true),
            ("é", "?", true),
            ("É", "*é*", true),
            ("e\u{301}", "*é*", false),
        ] {
            let value = Value::String(text.into());
            let pattern = Value::String(pattern.into());
            assert_eq!(
                wildcard(&value, BinaryOp::Like, &pattern).unwrap(),
                Value::Bool(expected),
                "{text:?} {pattern:?}"
            );
            assert_eq!(
                wildcard(&value, BinaryOp::NotLike, &pattern).unwrap(),
                Value::Bool(!expected)
            );
        }
        assert_eq!(
            wildcard(
                &Value::String("B".into()),
                BinaryOp::CLike,
                &Value::String("[a-c]".into())
            )
            .unwrap(),
            Value::Bool(false)
        );
        assert_eq!(
            wildcard(
                &Value::String("B".into()),
                BinaryOp::CNotLike,
                &Value::String("[a-c]".into())
            )
            .unwrap(),
            Value::Bool(true)
        );
        for pattern in ["[", "[]", "[z-a]", "[abc"] {
            assert!(wildcard(
                &Value::String("x".into()),
                BinaryOp::Like,
                &Value::String(pattern.into())
            )
            .is_err());
        }
    }

    #[test]
    fn wildcard_collection_results_are_matching_strings_and_null_scalar_is_empty_text() {
        let array = Value::Array(vec![
            Value::Int(1),
            Value::Int(2),
            Value::Null,
            Value::String("abc".into()),
        ]);
        assert_eq!(
            wildcard(&array, BinaryOp::Like, &Value::String("?".into())).unwrap(),
            Value::Array(vec![Value::String("1".into()), Value::String("2".into())])
        );
        assert_eq!(
            wildcard(&array, BinaryOp::NotLike, &Value::String("?".into())).unwrap(),
            Value::Array(vec![
                Value::String(String::new()),
                Value::String("abc".into())
            ])
        );
        assert_eq!(
            wildcard(&Value::Null, BinaryOp::Like, &Value::String("*".into())).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            wildcard(&Value::NoOutput, BinaryOp::Like, &Value::String("*".into())).unwrap(),
            Value::Array(Vec::new())
        );
    }

    #[test]
    fn selected_object_wildcards_share_conversion_with_named_and_positional_where_property() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let select = BoundArgs {
            positional: vec![Value::String("FullName".into())],
            named: BTreeMap::new(),
        };
        let (selected, _) = evaluator
            .transform(
                "select-object",
                &select,
                &[
                    Value::Record(BTreeMap::from([(
                        "FullName".into(),
                        Value::String(r"C:\owned\src\资料😀".into()),
                    )])),
                    Value::Record(BTreeMap::from([(
                        "FullName".into(),
                        Value::String(r"C:\owned\other".into()),
                    )])),
                ],
            )
            .unwrap();
        assert_eq!(
            ps_string(&selected.values[0]).unwrap(),
            r"@{FullName=C:\owned\src\资料😀}"
        );
        let pattern = Value::String("*src*".into());
        wildcard_supports_selected(&pattern, BinaryOp::Like).unwrap();
        assert_eq!(
            wildcard(&selected.values[0], BinaryOp::Like, &pattern).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            wildcard(
                &selected.values[0],
                BinaryOp::Like,
                &Value::String("*FullName=*".into())
            )
            .unwrap(),
            Value::Bool(true)
        );
        for args in [
            BoundArgs {
                positional: vec![Value::String("FullName".into()), pattern.clone()],
                named: BTreeMap::from([("like".into(), Value::Bool(true))]),
            },
            BoundArgs {
                positional: vec![pattern.clone()],
                named: BTreeMap::from([
                    ("property".into(), Value::String("FullName".into())),
                    ("like".into(), Value::Bool(true)),
                ]),
            },
        ] {
            let (filtered, _) = evaluator
                .transform("where-object", &args, &selected.values)
                .unwrap();
            assert_eq!(filtered.values, vec![selected.values[0].clone()]);
        }
        let ordered = Value::Object(
            NativeObject::new(
                ObjectKind::Selected,
                BTreeMap::from([("A".into(), Value::Int(1)), ("B".into(), Value::Null)]),
            )
            .with_display(ObjectDisplay::Selected {
                property_order: vec!["B".into(), "A".into()],
            }),
        );
        assert_eq!(ps_string(&ordered).unwrap(), "@{B=; A=1}");
    }

    #[test]
    fn comparisons_share_left_coercion_null_order_and_all_sensitive_variants() {
        for (left, operator, right, expected) in [
            (
                Value::Int(1),
                BinaryOp::Eq,
                Value::String("01".into()),
                true,
            ),
            (
                Value::String("01".into()),
                BinaryOp::Eq,
                Value::Int(1),
                false,
            ),
            (Value::Int(1), BinaryOp::Lt, Value::String("2".into()), true),
            (
                Value::Int(2),
                BinaryOp::Gt,
                Value::String("01".into()),
                true,
            ),
            (
                Value::String("2".into()),
                BinaryOp::Gt,
                Value::Int(10),
                true,
            ),
            (
                Value::Int(1),
                BinaryOp::Ne,
                Value::String("api".into()),
                true,
            ),
            (
                Value::Bool(false),
                BinaryOp::Lt,
                Value::String("false".into()),
                true,
            ),
            (Value::Bool(true), BinaryOp::Gt, Value::Int(2), false),
            (
                Value::Null,
                BinaryOp::Lt,
                Value::String(String::new()),
                true,
            ),
            (
                Value::String(String::new()),
                BinaryOp::Gt,
                Value::Null,
                true,
            ),
            (Value::NoOutput, BinaryOp::Eq, Value::Null, true),
            (Value::NoOutput, BinaryOp::Lt, Value::Int(0), true),
        ] {
            assert_eq!(
                comparison(&left, operator, &right).unwrap(),
                Value::Bool(expected)
            );
        }
        let upper = Value::String("A".into());
        let lower = Value::String("a".into());
        for (operator, expected) in [
            (BinaryOp::Eq, true),
            (BinaryOp::Ne, false),
            (BinaryOp::Gt, false),
            (BinaryOp::Ge, true),
            (BinaryOp::Lt, false),
            (BinaryOp::Le, true),
            (BinaryOp::CEq, false),
            (BinaryOp::CNe, true),
            (BinaryOp::CGt, true),
            (BinaryOp::CGe, true),
            (BinaryOp::CLt, false),
            (BinaryOp::CLe, false),
        ] {
            assert_eq!(
                comparison(&upper, operator, &lower).unwrap(),
                Value::Bool(expected),
                "{operator:?}"
            );
        }
        assert_eq!(
            comparison(
                &Value::String("aB".into()),
                BinaryOp::CLt,
                &Value::String("Ab".into())
            )
            .unwrap(),
            Value::Bool(true)
        );
        assert!(comparison(&Value::Int(1), BinaryOp::Lt, &Value::String("api".into())).is_err());
        assert!(comparison(
            &Value::String("a-b".into()),
            BinaryOp::CLt,
            &Value::String("ab".into())
        )
        .is_err());
    }

    #[test]
    fn comparison_collection_results_keep_original_values_not_boolean_or_strings() {
        let values = Value::Array(vec![Value::Int(1), Value::Int(2), Value::Int(3)]);
        assert_eq!(
            comparison(&values, BinaryOp::Lt, &Value::String("3".into())).unwrap(),
            Value::Array(vec![Value::Int(1), Value::Int(2)])
        );
        assert_eq!(
            comparison(&values, BinaryOp::Ne, &Value::String("2".into())).unwrap(),
            Value::Array(vec![Value::Int(1), Value::Int(3)])
        );
        assert_eq!(
            comparison(
                &Value::Array(vec![
                    Value::Int(1),
                    Value::String("1".into()),
                    Value::Bool(true),
                ]),
                BinaryOp::Eq,
                &Value::Int(1)
            )
            .unwrap(),
            Value::Array(vec![
                Value::Int(1),
                Value::String("1".into()),
                Value::Bool(true)
            ])
        );
        assert_eq!(
            comparison(
                &Value::Array(vec![Value::Bool(false)]),
                BinaryOp::Eq,
                &Value::Bool(false)
            )
            .unwrap(),
            Value::Array(vec![Value::Bool(false)])
        );
        assert_eq!(
            comparison(&Value::Array(Vec::new()), BinaryOp::Eq, &Value::Null).unwrap(),
            Value::Array(Vec::new())
        );
        assert_eq!(
            comparison(
                &Value::Array(vec![
                    Value::String("a".into()),
                    Value::String("B".into()),
                    Value::String("c".into()),
                ]),
                BinaryOp::CLt,
                &Value::String("b".into())
            )
            .unwrap(),
            Value::Array(vec![Value::String("a".into())])
        );
    }

    #[test]
    fn comparison_operators_execute_in_assignments_if_foreach_and_command_arguments() {
        let (_, stdout, _) = run(vec![
            set(
                "ok",
                Expr::Binary(Box::new(string("A")), BinaryOp::CEq, Box::new(string("A"))),
            ),
            Statement::If {
                branches: vec![(local("ok"), script(vec![expression(string("assigned"))]))],
                otherwise: Script::default(),
            },
            Statement::Foreach {
                variable: "i".into(),
                iterable: Expr::Array(vec![int(1), int(2), int(3)]),
                body: script(vec![Statement::If {
                    branches: vec![(
                        Expr::Binary(Box::new(local("i")), BinaryOp::Lt, Box::new(int(3))),
                        script(vec![expression(local("i"))]),
                    )],
                    otherwise: Script::default(),
                }]),
            },
            Statement::Pipeline(pipeline(vec![command(
                "write-output",
                vec![positional(Expr::Binary(
                    Box::new(string("a")),
                    BinaryOp::CLt,
                    Box::new(string("A")),
                ))],
            )])),
        ]);
        assert_eq!(stdout, "assigned\n1\n2\nTrue\n");
    }

    #[test]
    fn simplified_where_all_comparisons_share_engine_and_preserve_filtered_array_truth() {
        let mut context = context();
        let mut output = CapturedOutput::default();
        let mut evaluator = evaluator(&mut context, &mut output);
        let input = [
            Value::Record(BTreeMap::from([(
                "Value".into(),
                Value::String("a".into()),
            )])),
            Value::Record(BTreeMap::from([(
                "Value".into(),
                Value::String("A".into()),
            )])),
        ];
        for (parameter, expected) in [
            ("eq", 2),
            ("ne", 0),
            ("gt", 0),
            ("ge", 2),
            ("lt", 0),
            ("le", 2),
            ("ceq", 1),
            ("cne", 1),
            ("cgt", 1),
            ("cge", 2),
            ("clt", 0),
            ("cle", 1),
        ] {
            let args = BoundArgs {
                positional: vec![Value::String("Value".into()), Value::String("a".into())],
                named: BTreeMap::from([(parameter.into(), Value::Bool(true))]),
            };
            let (filtered, _) = evaluator.transform("where-object", &args, &input).unwrap();
            assert_eq!(filtered.values.len(), expected, "{parameter}");
        }
        let args = BoundArgs {
            positional: Vec::new(),
            named: BTreeMap::from([
                ("property".into(), Value::String("Value".into())),
                ("value".into(), Value::Int(3)),
                ("lt".into(), Value::Bool(true)),
            ]),
        };
        let numeric = Value::Record(BTreeMap::from([("Value".into(), Value::Int(2))]));
        assert_eq!(
            evaluator
                .transform("where-object", &args, std::slice::from_ref(&numeric))
                .unwrap()
                .0
                .values,
            vec![numeric]
        );
        let args = BoundArgs {
            positional: vec![Value::String("Value".into()), Value::Bool(false)],
            named: BTreeMap::from([("eq".into(), Value::Bool(true))]),
        };
        let false_array = Value::Record(BTreeMap::from([(
            "Value".into(),
            Value::Array(vec![Value::Bool(false)]),
        )]));
        assert!(evaluator
            .transform("where-object", &args, &[false_array])
            .unwrap()
            .0
            .values
            .is_empty());
    }
}
#[test]
fn combined_output_quota_failure_latches_before_formatter_cleanup() {
    let mut host = CapturedOutput::default();
    {
        let mut output = LimitedOutput {
            output: &mut host,
            bytes: 0,
            maximum: 3,
            failure: None,
        };
        output.write(Stream::Output, b"12").unwrap();
        assert!(output.write(Stream::Error, b"34").is_err());
        assert!(output.write(Stream::Error, b"3").is_err());
    }
    assert_eq!(host.stdout, b"12");
    assert!(host.stderr.is_empty());
}
