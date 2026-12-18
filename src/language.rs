// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! Static function binding. No source is evaluated while constructing this plan.
use crate::model::*;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone)]
struct Function {
    parameters: Vec<(String, Option<Expr>)>,
    body: Script,
    script_path: Option<std::path::PathBuf>,
}

#[cfg(test)]
pub(crate) fn lower(script: Script) -> Result<Script, Unsupported> {
    lower_inner(script, None)
}

pub(crate) fn lower_files(script: Script, context: &Context) -> Result<Script, Unsupported> {
    lower_inner(script, Some(context))
}

fn lower_inner(mut script: Script, context: Option<&Context>) -> Result<Script, Unsupported> {
    let (_, source_cost) =
        crate::eval::script_size(&script, 64).map_err(|error| Unsupported::new(error.message))?;
    let mut functions = BTreeMap::new();
    let mut definitions = Vec::new();
    let mut executable = Vec::new();
    let mut started = false;
    for statement in script.statements {
        if let Statement::Function {
            name,
            parameters,
            body,
        } = statement
        {
            if started
                || crate::intrinsics::canonical(&name) != name
                || functions.contains_key(&name)
            {
                return Err(Unsupported::new(
                    "functions require unique static prefix definitions without alias collisions",
                ));
            }
            definitions.push(name.clone());
            functions.insert(
                name,
                Function {
                    parameters,
                    body,
                    script_path: None,
                },
            );
        } else {
            started = true;
            executable.push(statement);
        }
    }
    script.statements = executable;
    let mut binder = Binder {
        functions,
        active: BTreeSet::new(),
        called: BTreeSet::new(),
        nodes: 0,
        source_cost,
        expansion_bytes: 0,
        loader: context.map(|context| crate::script_files::Loader::new(context, source_cost)),
    };
    binder.script(&mut script, 0, 0)?;
    // Unused definitions are still checked, including all their nested branches.
    for name in definitions {
        if !binder.called.contains(&name) {
            let body = binder.call(&name, &[], 0)?;
            script.statements.push(Statement::If {
                branches: vec![(
                    Expr::Literal(Value::Bool(false)),
                    Script {
                        statements: vec![Statement::Pipeline(Pipeline {
                            stages: vec![Stage::Block(body)],
                            redirections: Vec::new(),
                        })],
                    },
                )],
                otherwise: Script::default(),
            });
        }
    }
    Ok(script)
}

struct Binder<'a> {
    functions: BTreeMap<String, Function>,
    active: BTreeSet<String>,
    called: BTreeSet<String>,
    nodes: usize,
    source_cost: usize,
    expansion_bytes: usize,
    loader: Option<crate::script_files::Loader<'a>>,
}

fn assignment(name: String, expression: Expr) -> Statement {
    Statement::Assignment {
        target: Variable::Local(name),
        op: AssignOp::Bind,
        value: Script {
            statements: vec![Statement::Pipeline(Pipeline {
                stages: vec![Stage::Expression(expression)],
                redirections: Vec::new(),
            })],
        },
    }
}

impl Binder<'_> {
    fn tick(&mut self, depth: usize) -> Result<(), Unsupported> {
        self.nodes += 1;
        if depth > 48 || self.nodes > 16_384 {
            return Err(Unsupported::new(
                "static language plan expansion limit exceeded",
            ));
        }
        Ok(())
    }

    fn call(
        &mut self,
        name: &str,
        arguments: &[Argument],
        depth: usize,
    ) -> Result<Script, Unsupported> {
        self.tick(depth)?;
        // Charge before cloning any definition/default payload. Charging the
        // entire source is conservative and also bounds repeated large defaults.
        self.expansion_bytes = self
            .expansion_bytes
            .checked_add(self.source_cost)
            .filter(|bytes| *bytes <= 8 * 1024 * 1024)
            .ok_or_else(|| Unsupported::new("static function plan byte limit exceeded"))?;
        if !self.active.insert(name.into()) {
            return Err(Unsupported::new("recursive functions require fallback"));
        }
        self.called.insert(name.into());
        let function = self.functions[name].clone();
        let mut bound = BTreeMap::new();
        let mut positional = Vec::new();
        let mut values = Vec::new();
        let mut index = 0;
        while index < arguments.len() {
            let (parameter, expression) = match &arguments[index] {
                Argument::Named(parameter, value) => {
                    let parameter = parameter.to_ascii_lowercase();
                    if !function
                        .parameters
                        .iter()
                        .any(|(name, _)| name == &parameter)
                    {
                        return Err(Unsupported::new(
                            "function parameter requires an exact declared name",
                        ));
                    }
                    let expression = if let Some(value) = value {
                        value.clone()
                    } else {
                        index += 1;
                        let Some(Argument::Positional(value)) = arguments.get(index) else {
                            return Err(Unsupported::new(
                                "function named parameter requires a value",
                            ));
                        };
                        value.clone()
                    };
                    (Some(parameter), expression)
                }
                Argument::Positional(value) => (None, value.clone()),
            };
            let temporary = format!(":argument{}", values.len());
            if let Some(parameter) = parameter {
                if bound.insert(parameter, temporary.clone()).is_some() {
                    return Err(Unsupported::new("duplicate function argument"));
                }
            } else {
                positional.push(temporary.clone());
            }
            values.push(assignment(temporary, expression));
            index += 1;
        }
        let mut positional = positional.into_iter();
        for (name, _) in &function.parameters {
            if !bound.contains_key(name) {
                if let Some(value) = positional.next() {
                    bound.insert(name.clone(), value);
                }
            }
        }
        if positional.next().is_some() {
            return Err(Unsupported::new(
                "extra function arguments and $args require fallback",
            ));
        }
        // Explicit arguments bind before defaults, regardless of declaration order.
        // An unbound later parameter still resolves through the caller's scope.
        for (name, _) in &function.parameters {
            if let Some(temporary) = bound.get(name) {
                values.push(assignment(
                    name.clone(),
                    Expr::Variable(Variable::Local(temporary.clone())),
                ));
            }
        }
        for (name, default) in &function.parameters {
            if !bound.contains_key(name) {
                values.push(assignment(
                    name.clone(),
                    default.clone().unwrap_or(Expr::Literal(Value::Null)),
                ));
            }
        }
        values.extend(function.body.statements);
        let mut body = Script { statements: values };
        if let Some(path) = &function.script_path {
            self.loader
                .as_mut()
                .expect("file function has loader")
                .push_scope(path.clone());
        }
        self.script(&mut body, depth + 1, 0)?;
        if function.script_path.is_some() {
            self.loader
                .as_mut()
                .expect("file function has loader")
                .pop_scope();
        }
        self.active.remove(name);
        Ok(body)
    }

    fn script(
        &mut self,
        script: &mut Script,
        depth: usize,
        loops: usize,
    ) -> Result<(), Unsupported> {
        self.tick(depth)?;
        for statement in &mut script.statements {
            self.tick(depth)?;
            match statement {
                Statement::SetMember { target, value } => {
                    self.expr(target, depth + 1, loops)?;
                    self.expr(value, depth + 1, loops)?;
                }
                Statement::Function { .. } => {
                    return Err(Unsupported::new(
                        "nested or conditional function definitions require fallback",
                    ))
                }
                Statement::Break | Statement::Continue if loops == 0 => {
                    return Err(Unsupported::new("nonlocal loop control requires fallback"))
                }
                Statement::Break | Statement::Continue => {}
                Statement::Pipeline(value) => self.pipeline(value, depth + 1, loops)?,
                Statement::Assignment { value, .. } => self.script(value, depth + 1, loops)?,
                Statement::If {
                    branches,
                    otherwise,
                } => {
                    for (condition, body) in branches {
                        self.expr(condition, depth + 1, loops)?;
                        self.script(body, depth + 1, loops)?;
                    }
                    self.script(otherwise, depth + 1, loops)?;
                }
                Statement::Foreach { iterable, body, .. } => {
                    self.expr(iterable, depth + 1, loops)?;
                    self.script(body, depth + 1, loops + 1)?;
                }
                Statement::Loop {
                    initial,
                    condition,
                    body,
                    repeat,
                    ..
                } => {
                    self.script(initial, depth + 1, loops)?;
                    self.expr(condition, depth + 1, loops + 1)?;
                    self.script(body, depth + 1, loops + 1)?;
                    self.script(repeat, depth + 1, loops + 1)?;
                }
                Statement::Return(value) => {
                    if let Some(value) = value {
                        self.pipeline(value, depth + 1, loops)?;
                    }
                }
                Statement::Exit(value) => {
                    if let Some(value) = value {
                        self.expr(value, depth + 1, loops)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn pipeline(
        &mut self,
        pipeline: &mut Pipeline,
        depth: usize,
        loops: usize,
    ) -> Result<(), Unsupported> {
        for (index, stage) in pipeline.stages.iter_mut().enumerate() {
            if let Stage::Invoke { target, arguments } = stage {
                let name = self
                    .loader
                    .as_ref()
                    .and_then(|loader| loader.target(target))
                    .filter(|name| {
                        std::path::Path::new(name)
                            .extension()
                            .is_some_and(|extension| extension.eq_ignore_ascii_case("ps1"))
                    })
                    .ok_or_else(|| {
                        Unsupported::new(
                        "dynamic script target requires a proven literal or script-relative path",
                    )
                    })?;
                *stage = Stage::Command(Command {
                    name,
                    arguments: std::mem::take(arguments),
                });
            }
            match stage {
                Stage::Command(command) => {
                    for argument in &mut command.arguments {
                        if let Argument::Positional(value) | Argument::Named(_, Some(value)) =
                            argument
                        {
                            self.expr(value, depth + 1, loops)?;
                        }
                    }
                    let name = command.name.to_ascii_lowercase();
                    if self.functions.contains_key(&name) {
                        if index != 0 {
                            return Err(Unsupported::new(
                                "function pipeline input requires advanced binding",
                            ));
                        }
                        if command.arguments.iter().any(|argument| match argument {
                            Argument::Positional(value) | Argument::Named(_, Some(value)) => {
                                crate::frontend::function_argument_has_effects(value)
                            }
                            _ => false,
                        }) {
                            return Err(Unsupported::new(
                                "function argument scope mutations require caller-frame binding",
                            ));
                        }
                        *stage = Stage::Block(self.call(&name, &command.arguments, depth + 1)?);
                    } else if std::path::Path::new(&command.name)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("ps1"))
                    {
                        if index != 0 {
                            return Err(Unsupported::new(
                                "script pipeline input requires advanced binding",
                            ));
                        }
                        if command.arguments.iter().any(|argument| match argument {
                            Argument::Positional(value) | Argument::Named(_, Some(value)) => {
                                crate::frontend::function_argument_has_effects(value)
                            }
                            _ => false,
                        }) {
                            return Err(Unsupported::new(
                                "script argument mutations require caller-frame binding",
                            ));
                        }
                        let loader = self.loader.as_mut().ok_or_else(|| {
                            Unsupported::new("script file loading requires invocation context")
                        })?;
                        let (path, mut parsed) = loader.load(&command.name)?;
                        let (_, cost) = crate::eval::script_size(&parsed, 64)
                            .map_err(|error| Unsupported::new(error.message))?;
                        self.source_cost = self.source_cost.max(cost);
                        let Statement::Function {
                            parameters,
                            mut body,
                            ..
                        } = parsed.statements.remove(0)
                        else {
                            unreachable!("script loader returns a parameterized body")
                        };
                        let saved = self.functions.clone();
                        let called = self.called.clone();
                        let mut local_names = Vec::new();
                        let mut executable = Vec::new();
                        let mut started = false;
                        for statement in body.statements {
                            if let Statement::Function {
                                name,
                                parameters,
                                body,
                            } = statement
                            {
                                if started
                                    || local_names.contains(&name)
                                    || crate::intrinsics::canonical(&name) != name
                                {
                                    return Err(Unsupported::new(
                                        "script functions require unique static prefix definitions",
                                    ));
                                }
                                local_names.push(name.clone());
                                self.functions.insert(
                                    name,
                                    Function {
                                        parameters,
                                        body,
                                        script_path: Some(path.clone()),
                                    },
                                );
                            } else {
                                started = true;
                                executable.push(statement);
                            }
                        }
                        body.statements = executable;
                        let key = format!(":file{}", self.nodes);
                        self.functions.insert(
                            key.clone(),
                            Function {
                                parameters,
                                body,
                                script_path: Some(path.clone()),
                            },
                        );
                        let mut body = self.call(&key, &command.arguments, depth + 1)?;
                        for name in local_names {
                            let checked = self.call(&name, &[], depth + 1)?;
                            body.statements.push(Statement::If {
                                branches: vec![(
                                    Expr::Literal(Value::Bool(false)),
                                    Script {
                                        statements: vec![Statement::Pipeline(Pipeline {
                                            stages: vec![Stage::Block(checked)],
                                            redirections: Vec::new(),
                                        })],
                                    },
                                )],
                                otherwise: Script::default(),
                            });
                        }
                        self.functions = saved;
                        self.called = called;
                        self.loader.as_mut().expect("loader retained").leave(&path);
                        *stage = Stage::ScriptFile {
                            path,
                            body,
                            entry: false,
                        };
                    }
                }
                Stage::Expression(value) => self.expr(value, depth + 1, loops)?,
                Stage::Block(value) => self.script(value, depth + 1, 0)?,
                Stage::ScriptFile { body, .. } => self.script(body, depth + 1, 0)?,
                Stage::Invoke { .. } => unreachable!("invocations lowered before traversal"),
            }
        }
        for redirect in &mut pipeline.redirections {
            if let RedirectTarget::File(value) = &mut redirect.target {
                self.expr(value, depth + 1, loops)?;
            }
        }
        Ok(())
    }

    fn expr(&mut self, expr: &mut Expr, depth: usize, loops: usize) -> Result<(), Unsupported> {
        self.tick(depth)?;
        if matches!(expr, Expr::Variable(Variable::Local(name)) if matches!(name.as_str(), "psscriptroot" | "pscommandpath"))
        {
            if let Some(value) = self.loader.as_ref().and_then(|loader| loader.target(expr)) {
                *expr = Expr::Literal(Value::String(value));
            }
        }
        match expr {
            Expr::Call(target, arguments) => {
                self.expr(target, depth + 1, loops)?;
                for argument in arguments {
                    self.expr(argument, depth + 1, loops)?;
                }
            }
            Expr::Array(values) => {
                for value in values {
                    self.expr(value, depth + 1, loops)?;
                }
            }
            Expr::Hashtable(values) => {
                for (_, value) in values {
                    self.expr(value, depth + 1, loops)?;
                }
            }
            Expr::Member(value, _) | Expr::Unary(_, value) => self.expr(value, depth + 1, loops)?,
            Expr::Index(left, right) | Expr::Binary(left, _, right) => {
                self.expr(left, depth + 1, loops)?;
                self.expr(right, depth + 1, loops)?;
            }
            Expr::Interpolated(parts) => {
                for part in parts {
                    if let StringPart::Expression(value) = part {
                        self.expr(value, depth + 1, loops)?;
                    }
                }
            }
            Expr::Block(script) => self.script(script, depth + 1, 0)?,
            Expr::Subexpression(script) | Expr::Collect(script) => {
                self.script(script, depth + 1, loops)?
            }
            _ => {}
        }
        Ok(())
    }
}
