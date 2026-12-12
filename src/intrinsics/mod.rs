// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;

pub mod content;
pub mod environment;
pub mod filesystem;
pub mod json;

pub fn canonical(name: &str) -> String {
    let name = name.to_ascii_lowercase();
    match name.as_str() {
        "gci" | "dir" | "ls" => "get-childitem",
        "where" | "?" => "where-object",
        "foreach" | "%" => "foreach-object",
        "select" => "select-object",
        "echo" | "write" => "write-output",
        "gc" | "cat" | "type" => "get-content",
        "sc" => "set-content",
        "ac" => "add-content",
        "sls" => "select-string",
        "gi" => "get-item",
        "ni" => "new-item",
        "cp" | "copy" | "cpi" => "copy-item",
        "mv" | "move" | "mi" => "move-item",
        "ren" | "rni" => "rename-item",
        "rm" | "del" | "ri" => "remove-item",
        "cd" | "chdir" | "sl" => "set-location",
        "pwd" | "gl" => "get-location",
        "sort" => "sort-object",
        "measure" => "measure-object",
        "si" => "set-item",
        "cli" => "clear-item",
        "cls" | "clear" => "clear-host",
        _ => return name,
    }
    .to_owned()
}

pub fn spec(name: &str) -> Option<CommandSpec> {
    let name = canonical(name);
    filesystem::spec(&name)
        .or_else(|| content::spec(&name))
        .or_else(|| json::spec(&name))
        .or_else(|| environment::spec(&name))
}

pub(crate) const NAMES: &[&str] = &[
    "Get-ChildItem",
    "Get-Item",
    "Test-Path",
    "Resolve-Path",
    "Join-Path",
    "Split-Path",
    "Get-Location",
    "Set-Location",
    "New-Item",
    "Copy-Item",
    "Move-Item",
    "Rename-Item",
    "Remove-Item",
    "Get-Content",
    "Set-Content",
    "Add-Content",
    "Out-File",
    "Select-String",
    "Where-Object",
    "ForEach-Object",
    "Select-Object",
    "Write-Output",
    "Write-Error",
    "Sort-Object",
    "Measure-Object",
    "ConvertTo-Json",
    "ConvertFrom-Json",
    "Set-Item",
    "Clear-Item",
    "Clear-Host",
    "Write-Host",
    "Write-Warning",
];

pub fn display_name(name: &str) -> String {
    let canonical = canonical(name);
    NAMES
        .iter()
        .copied()
        .find(|candidate| candidate.eq_ignore_ascii_case(&canonical))
        .unwrap_or(name)
        .to_owned()
}

pub fn execute(
    name: &str,
    arguments: &BoundArgs,
    input: &[Value],
    context: &mut Context,
) -> Result<CommandOutput, EngineError> {
    context.check_cancelled()?;
    let name = canonical(name);
    let mut result = if environment::handles(arguments) {
        if !input.is_empty() {
            return Err(EngineError::new(
                "environment pipeline binding requires pwsh",
            ));
        }
        environment::execute(&name, arguments, context)
    } else if filesystem::spec(&name).is_some() {
        filesystem::execute(&name, arguments, input, context)
    } else if content::spec(&name).is_some() {
        content::execute(&name, arguments, input, context)
    } else if json::spec(&name).is_some() {
        json::execute(&name, arguments, input, context)
    } else {
        Err(EngineError::new(format!(
            "Intrinsic not implemented: {name}"
        )))
    }?;
    result.error_records.extend(
        std::mem::take(&mut result.errors)
            .into_iter()
            .map(|message| NativeErrorRecord::new(display_name(&name), message)),
    );
    if result.values.len() > context.limits.max_values {
        return Err(EngineError::new("pipeline value limit exceeded"));
    }
    Ok(result)
}
