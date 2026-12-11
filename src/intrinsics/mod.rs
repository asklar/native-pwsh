// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::model::*;

pub mod content;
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
        _ => return name,
    }
    .to_owned()
}

pub fn spec(name: &str) -> Option<CommandSpec> {
    let name = canonical(name);
    filesystem::spec(&name)
        .or_else(|| content::spec(&name))
        .or_else(|| json::spec(&name))
}

pub fn display_name(name: &str) -> String {
    match canonical(name).as_str() {
        "get-childitem" => "Get-ChildItem",
        "get-item" => "Get-Item",
        "test-path" => "Test-Path",
        "resolve-path" => "Resolve-Path",
        "join-path" => "Join-Path",
        "split-path" => "Split-Path",
        "get-location" => "Get-Location",
        "set-location" => "Set-Location",
        "new-item" => "New-Item",
        "copy-item" => "Copy-Item",
        "move-item" => "Move-Item",
        "rename-item" => "Rename-Item",
        "remove-item" => "Remove-Item",
        "get-content" => "Get-Content",
        "set-content" => "Set-Content",
        "add-content" => "Add-Content",
        "out-file" => "Out-File",
        "select-string" => "Select-String",
        "where-object" => "Where-Object",
        "foreach-object" => "ForEach-Object",
        "select-object" => "Select-Object",
        "write-output" => "Write-Output",
        "write-error" => "Write-Error",
        "sort-object" => "Sort-Object",
        "measure-object" => "Measure-Object",
        "convertto-json" => "ConvertTo-Json",
        "convertfrom-json" => "ConvertFrom-Json",
        _ => return name.to_owned(),
    }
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
    let mut result = if filesystem::spec(&name).is_some() {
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
