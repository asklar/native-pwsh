// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::{
    eval, frontend, language, Completion, Context, EngineError, Output, Script, Statement,
    Unsupported,
};
use std::collections::{BTreeMap, BTreeSet};

/// One native execution session. No process-global variables or fallback host.
pub struct Session {
    pub context: Context,
    state: eval::ExecutionState,
    functions: BTreeMap<String, Statement>,
}

#[derive(Debug)]
pub enum SessionError {
    Unsupported(Unsupported),
    Execution(EngineError),
}

impl std::fmt::Display for SessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(error) => write!(formatter, "Unsupported: {error}"),
            Self::Execution(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for SessionError {}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SessionCompletion {
    pub completion: Completion,
    pub exited: bool,
}

impl Session {
    pub fn new(context: Context) -> Self {
        Self {
            context,
            state: eval::ExecutionState::default(),
            functions: BTreeMap::new(),
        }
    }

    pub fn needs_more_input(source: &str) -> bool {
        frontend::incomplete(source)
    }

    pub fn command_names(&self) -> impl Iterator<Item = &str> {
        crate::intrinsics::NAMES
            .iter()
            .copied()
            .chain(self.functions.keys().map(String::as_str))
    }

    pub fn variable_names(&self) -> impl Iterator<Item = &str> {
        self.state
            .locals
            .keys()
            .filter(|name| !name.starts_with(':'))
            .map(String::as_str)
            .chain(["true", "false", "null", "PWD", "?", "LASTEXITCODE"])
    }

    pub fn environment_names(&self) -> impl Iterator<Item = &str> {
        self.context
            .environment
            .keys()
            .filter_map(|name| name.to_str())
    }

    /// Validate the complete submission against current state, then execute it.
    /// Rejection leaves the session unchanged. Runtime failures retain effects
    /// already performed and never invoke PowerShell or replay the submission.
    pub fn execute(
        &mut self,
        source: &str,
        output: &mut dyn Output,
    ) -> Result<SessionCompletion, SessionError> {
        let (script, functions, cwd) = self.prepare(source).map_err(SessionError::Unsupported)?;
        self.functions = functions;
        self.context.cwd = cwd;
        let (completion, exited) =
            eval::execute_stateful(&script, &mut self.context, output, &mut self.state)
                .map_err(SessionError::Execution)?;
        Ok(SessionCompletion { completion, exited })
    }

    fn prepare(
        &self,
        source: &str,
    ) -> Result<(Script, BTreeMap<String, Statement>, std::path::PathBuf), Unsupported> {
        if source.len() > self.context.limits.max_source_bytes {
            return Err(Unsupported::new("source limit exceeded"));
        }
        let parsed = frontend::parse_unbound(source)?;
        let mut bytes = source.len();
        for definition in self.functions.values() {
            let (_, cost) = eval::script_size(
                &Script {
                    statements: vec![definition.clone()],
                },
                self.context.limits.max_depth,
            )
            .map_err(|error| Unsupported::new(error.message))?;
            bytes = bytes
                .checked_add(cost)
                .filter(|bytes| *bytes <= self.context.limits.max_source_bytes)
                .ok_or_else(|| Unsupported::new("retained function limit exceeded"))?;
        }
        let mut functions = self.functions.clone();
        let mut definitions = BTreeSet::new();
        let mut executable = Vec::new();
        let mut started = false;
        for statement in parsed.statements {
            if let Statement::Function { ref name, .. } = statement {
                if started || !definitions.insert(name.clone()) {
                    return Err(Unsupported::new(
                        "functions require unique static prefix definitions",
                    ));
                }
                functions.insert(name.clone(), statement);
            } else {
                started = true;
                executable.push(statement);
            }
        }
        let mut combined = Script {
            statements: functions.values().cloned().chain(executable).collect(),
        };
        let (_, cost) = eval::script_size(&combined, self.context.limits.max_depth)
            .map_err(|error| Unsupported::new(error.message))?;
        if cost > self.context.limits.max_source_bytes {
            return Err(Unsupported::new(
                "retained function and source limit exceeded",
            ));
        }
        let mut snapshot = self.context.clone();
        snapshot.cwd = crate::intrinsics::filesystem::initial_location(&snapshot)
            .map_err(|error| Unsupported::new(format!("initial location: {error}")))?;
        combined = language::lower_files(combined, &snapshot)?;
        frontend::validate_stateful(&combined, &snapshot, &self.state.locals)?;
        Ok((combined, functions, snapshot.cwd))
    }
}
