// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use crate::formatter::OutputSession;
use crate::model::*;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

pub(crate) const NEWLINE: &str = if cfg!(windows) { "\r\n" } else { "\n" };

#[derive(Clone, Copy)]
enum Destination {
    Console(Stream),
    File(usize),
    Null,
}

struct NativeDestination {
    process: crate::process::pipeline::NativePipeline,
    context: Context,
    completion: Option<crate::process::pipeline::Completion>,
}

struct NativeOutput<'a> {
    output: &'a mut dyn Output,
    streaming: bool,
}

impl Output for NativeOutput<'_> {
    fn write(&mut self, stream: Stream, bytes: &[u8]) -> Result<(), EngineError> {
        if self.streaming {
            self.output.write_streamed(stream, bytes)
        } else {
            self.output.write(stream, bytes)
        }
    }
}

/// Open destinations before invoking a command, not after collecting its output.
pub struct PreparedSink {
    streaming: bool,
    files: Vec<File>,
    destinations: [Destination; 2],
    max_bytes: usize,
    written: usize,
    profile: RenderingProfile,
    cwd: String,
    file_session: Option<OutputSession>,
    native: Option<NativeDestination>,
}

pub fn prepare(
    redirections: &[ResolvedRedirection],
    context: &Context,
) -> Result<PreparedSink, EngineError> {
    context.check_cancelled()?;
    // Validate every target before the first destructive open.
    for redirection in redirections {
        stream_index(redirection.stream)?;
        match &redirection.target {
            ResolvedTarget::Stream(stream) => {
                if redirection.stream != 2 || *stream != 1 {
                    return Err(EngineError::new("Only 2>&1 stream merging is supported"));
                }
            }
            ResolvedTarget::File(path) => {
                checked_path(path, context)?;
            }
            ResolvedTarget::Null => {}
        }
    }
    let mut sink = PreparedSink {
        streaming: false,
        files: Vec::new(),
        destinations: [
            Destination::Console(Stream::Output),
            Destination::Console(Stream::Error),
        ],
        max_bytes: context.limits.max_output_bytes,
        written: 0,
        profile: context.rendering,
        cwd: context
            .cwd
            .to_str()
            .ok_or_else(|| EngineError::new("Non-Unicode rendering cwd is unsupported"))?
            .into(),
        file_session: None,
        native: None,
    };
    for redirection in redirections {
        let index = stream_index(redirection.stream)?;
        sink.destinations[index] = match &redirection.target {
            ResolvedTarget::Null => Destination::Null,
            ResolvedTarget::Stream(stream) => sink.destinations[stream_index(*stream)?],
            ResolvedTarget::File(path) => {
                let path = checked_path(path, context)?;
                let file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .append(redirection.append)
                    .truncate(!redirection.append)
                    .open(&path)
                    .map_err(|error| {
                        EngineError::new(format!("Redirection '{}': {error}", path.display()))
                    })?;
                let index = sink.files.len();
                sink.files.push(file);
                Destination::File(index)
            }
        };
    }
    // PowerShell merges into the final success destination, independent of the
    // textual order of 2>&1 and >. Destination opens above still run in order.
    if redirections
        .iter()
        .any(|redirection| matches!(redirection.target, ResolvedTarget::Stream(1)))
    {
        sink.destinations[1] = sink.destinations[0];
    }
    Ok(sink)
}

pub(crate) fn prepare_native(
    commands: &[crate::process::pipeline::Invocation],
    context: &Context,
) -> Result<PreparedSink, EngineError> {
    let mut sink = prepare(&[], context)?;
    let process = crate::process::pipeline::NativePipeline::start_stream(
        commands,
        context,
        context.native_console,
    )?;
    sink.file_session = Some(OutputSession::plain(context));
    sink.native = Some(NativeDestination {
        process,
        context: context.clone(),
        completion: None,
    });
    Ok(sink)
}

fn checked_path(path: &std::path::Path, context: &Context) -> Result<PathBuf, EngineError> {
    let text = path
        .to_str()
        .ok_or_else(|| EngineError::new("Non-Unicode redirection paths are unsupported"))?;
    crate::intrinsics::content::literal_path(text, context)
}

fn stream_index(stream: u8) -> Result<usize, EngineError> {
    match stream {
        1 => Ok(0),
        2 => Ok(1),
        _ => Err(EngineError::new(
            "Only success (1) and error (2) stream redirections are supported",
        )),
    }
}

impl PreparedSink {
    pub(crate) fn enable_streaming(&mut self) {
        self.streaming = true;
        if let Some(native) = &mut self.native {
            native.process.enable_streaming();
            if let Some(session) = &mut self.file_session {
                session.set_streaming(true);
            }
        }
    }

    pub(crate) fn native_completion(&self) -> Option<crate::process::pipeline::Completion> {
        self.native.as_ref().and_then(|native| native.completion)
    }

    pub(crate) fn poll_native_output(
        &mut self,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        if let Some(native) = &mut self.native {
            native.process.drain_output(
                &native.context,
                &mut NativeOutput {
                    output,
                    streaming: self.streaming,
                },
            )?;
        }
        Ok(())
    }

    pub fn write_structured_output(
        &mut self,
        values: &[Value],
        errors: &[NativeErrorRecord],
        session: &mut OutputSession,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        self.write_structured_chunk(values, errors, session, output)?;
        self.finish(output)
    }

    pub(crate) fn write_structured_chunk(
        &mut self,
        values: &[Value],
        errors: &[NativeErrorRecord],
        session: &mut OutputSession,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        self.write_output_session(values, &[], session, output)?;
        for error in errors {
            if matches!(self.destinations[1], Destination::Console(Stream::Output))
                && !error.host_terminating
            {
                self.write_host_record(error, output)?;
                continue;
            }
            self.write_record(error, output)?;
        }
        Ok(())
    }

    fn write_record(
        &mut self,
        error: &NativeErrorRecord,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        let mut profile = self.profile;
        if matches!(
            self.destinations[1],
            Destination::File(_) | Destination::Null
        ) && !error.host_terminating
        {
            profile.ansi = false;
        }
        let bytes = crate::formatter::render_error(
            &error.command,
            &error.message,
            &profile,
            self.max_bytes.saturating_sub(self.written),
        )?;
        if error.host_terminating {
            self.written = self
                .written
                .checked_add(bytes.len())
                .filter(|size| *size <= self.max_bytes)
                .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
            output.write(Stream::Error, &bytes)
        } else {
            self.write(Stream::Error, &bytes, output)
        }
    }

    fn write_host_record(
        &mut self,
        error: &NativeErrorRecord,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        let bytes = crate::formatter::render_error(
            &error.command,
            &error.message,
            &self.profile,
            self.max_bytes.saturating_sub(self.written),
        )?;
        self.written = self
            .written
            .checked_add(bytes.len())
            .filter(|size| *size <= self.max_bytes)
            .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
        output.write(Stream::Error, &bytes)
    }

    fn write_host_values(
        &mut self,
        values: &[Value],
        session: &mut OutputSession,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        for value in values {
            match value {
                Value::Array(values) => self.write_host_values(values, session, output)?,
                Value::ErrorRecord(error) => self.write_host_record(error, output)?,
                value => {
                    let bytes = session.render(std::slice::from_ref(value))?;
                    self.write(Stream::Output, &bytes, output)?;
                }
            }
        }
        Ok(())
    }

    pub fn collect_output(
        &mut self,
        values: Vec<Value>,
        errors: Vec<NativeErrorRecord>,
        session: &mut OutputSession,
        output: &mut dyn Output,
    ) -> Result<(Vec<Value>, Vec<NativeErrorRecord>), EngineError> {
        let result = self.collect_chunk(values, errors, session, output)?;
        self.finish(output)?;
        Ok(result)
    }

    pub(crate) fn collect_chunk(
        &mut self,
        values: Vec<Value>,
        errors: Vec<NativeErrorRecord>,
        session: &mut OutputSession,
        output: &mut dyn Output,
    ) -> Result<(Vec<Value>, Vec<NativeErrorRecord>), EngineError> {
        let mut retained = match self.destinations[0] {
            Destination::Console(Stream::Output) => values,
            _ => {
                self.write_output_session(&values, &[], session, output)?;
                Vec::new()
            }
        };
        let mut remaining = Vec::new();
        for error in errors {
            if error.host_terminating {
                self.write_record(&error, output)?;
                continue;
            }
            match self.destinations[1] {
                Destination::Console(Stream::Output) => retained.push(Value::ErrorRecord(error)),
                Destination::Console(Stream::Error) => remaining.push(error),
                Destination::File(_) | Destination::Null => self.write_record(&error, output)?,
            }
        }
        Ok((retained, remaining))
    }

    fn write(
        &mut self,
        stream: Stream,
        bytes: &[u8],
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        if self.streaming {
            if bytes.len() > self.max_bytes {
                return Err(EngineError::new("Output chunk byte limit exceeded"));
            }
        } else {
            self.written = self
                .written
                .checked_add(bytes.len())
                .filter(|size| *size <= self.max_bytes)
                .ok_or_else(|| EngineError::new("Output byte limit exceeded"))?;
        }
        if stream == Stream::Output {
            if let Some(native) = &mut self.native {
                return native.process.write_input(
                    bytes,
                    &native.context,
                    &mut NativeOutput {
                        output,
                        streaming: self.streaming,
                    },
                );
            }
        }
        if self.streaming {
            return match self.destinations[if stream == Stream::Output { 0 } else { 1 }] {
                Destination::Console(stream) => output.write_streamed(stream, bytes),
                _ => Err(EngineError::new(
                    "shell streaming requires an unredirected sink",
                )),
            };
        }
        let index = if stream == Stream::Output { 0 } else { 1 };
        match self.destinations[index] {
            Destination::Console(stream) => output.write(stream, bytes),
            Destination::File(index) => self.files[index].write_all(bytes).map_err(Into::into),
            Destination::Null => Ok(()),
        }
    }

    pub fn write_output_session(
        &mut self,
        values: &[Value],
        errors: &[String],
        session: &mut OutputSession,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        session.set_cwd(&self.cwd);
        let bytes = if self.native.is_some() {
            self.file_session
                .as_mut()
                .ok_or_else(|| EngineError::new("native input formatter is closed"))?
                .render(values)?
        } else {
            match self.destinations[0] {
                Destination::Console(_) => {
                    self.write_host_values(values, session, output)?;
                    Vec::new()
                }
                Destination::File(_) | Destination::Null => {
                    let plain = self.file_session.get_or_insert_with(|| {
                        OutputSession::for_file(
                            self.profile,
                            self.cwd.clone(),
                            self.max_bytes.saturating_sub(self.written),
                        )
                    });
                    plain.render(values)?
                }
            }
        };
        let mut error_bytes = Vec::new();
        for error in errors {
            let error = if matches!(self.destinations[1], Destination::File(_)) {
                Self::strip_ansi(error)
            } else {
                error.clone()
            };
            bounded_extend(&mut error_bytes, error.as_bytes(), self.max_bytes)?;
            bounded_extend(&mut error_bytes, NEWLINE.as_bytes(), self.max_bytes)?;
        }
        if !self.streaming
            && bytes.len().saturating_add(error_bytes.len())
                > self.max_bytes.saturating_sub(self.written)
        {
            return Err(EngineError::new("Output byte limit exceeded"));
        }
        self.write(Stream::Output, &bytes, output)?;
        self.write(Stream::Error, &error_bytes, output)
    }

    pub(crate) fn finish(&mut self, output: &mut dyn Output) -> Result<(), EngineError> {
        if let Some(mut session) = self.file_session.take() {
            self.write(Stream::Output, &session.finish_bytes()?, output)?;
        }
        if let Some(native) = &mut self.native {
            if native.completion.is_none() {
                native.process.close_input();
                let mut output = NativeOutput {
                    output,
                    streaming: self.streaming,
                };
                while let Some(chunk) = native.process.next(&native.context)? {
                    output.write(chunk.stream, &chunk.bytes)?;
                }
                native.completion = Some(native.process.finish(&native.context)?);
            }
        }
        Ok(())
    }

    fn strip_ansi(value: &str) -> String {
        let mut result = String::new();
        let mut characters = value.chars().peekable();
        while let Some(character) = characters.next() {
            if character == '\x1b' && characters.peek() == Some(&'[') {
                characters.next();
                for character in characters.by_ref() {
                    if ('@'..='~').contains(&character) {
                        break;
                    }
                }
            } else {
                result.push(character);
            }
        }
        result
    }

    pub fn write_native(
        &mut self,
        stdout: &[u8],
        stderr: &[u8],
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        if stdout.len().saturating_add(stderr.len()) > self.max_bytes.saturating_sub(self.written) {
            return Err(EngineError::new("Output byte limit exceeded"));
        }
        self.write(Stream::Output, stdout, output)?;
        self.write(Stream::Error, stderr, output)
    }
}

pub(crate) fn bounded_extend(
    bytes: &mut Vec<u8>,
    extra: &[u8],
    limit: usize,
) -> Result<(), EngineError> {
    if extra.len() > limit.saturating_sub(bytes.len()) {
        return Err(EngineError::new("Output byte limit exceeded"));
    }
    bytes.extend_from_slice(extra);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    #[cfg(windows)]
    fn native_input_preserves_finite_embedding_output_budget() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        context.limits.max_output_bytes = 16;
        let mut sink = prepare_native(
            &[crate::process::pipeline::Invocation {
                name: "more.com".into(),
                arguments: Vec::new(),
            }],
            &context,
        )
        .unwrap();
        let mut output = crate::model::CapturedOutput::default();
        sink.write(Stream::Output, b"12345678\n", &mut output)
            .unwrap();
        assert_eq!(
            sink.write(Stream::Output, b"12345678\n", &mut output)
                .unwrap_err()
                .message,
            "Output byte limit exceeded"
        );
    }

    impl PreparedSink {
        fn write_output(
            &mut self,
            values: &[Value],
            errors: &[String],
            output: &mut dyn Output,
        ) -> Result<(), EngineError> {
            let mut session =
                OutputSession::from_profile(self.profile, self.cwd.clone(), self.max_bytes);
            self.write_output_session(values, errors, &mut session, output)?;
            self.finish(output)?;
            session.finish(output)
        }
    }

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let parent = std::env::temp_dir();
            loop {
                let root = parent.join(format!(
                    "native-sink-fixture-{}-{}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                match std::fs::create_dir(&root) {
                    Ok(()) => return Self(root.join("output.txt")),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("Cannot create an owned sink fixture: {error}"),
                }
            }
        }
        fn context(&self) -> Context {
            let mut environment = std::env::vars_os().collect::<BTreeMap<_, _>>();
            environment.insert("TMP".into(), self.0.parent().unwrap().into());
            environment.insert("TEMP".into(), self.0.parent().unwrap().into());
            Context::from_snapshot(self.0.parent().unwrap().into(), environment)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.0.exists() {
                std::fs::remove_file(&self.0).unwrap();
            }
            let root = self.0.parent().unwrap();
            if root.exists() {
                std::fs::remove_dir(root).unwrap();
            }
        }
    }

    #[test]
    fn redirection_opens_before_work_and_append_preserves_bytes() {
        let fixture = Fixture::new();
        let context = fixture.context();
        std::fs::write(&fixture.0, b"old").unwrap();
        let mut redirection = ResolvedRedirection {
            stream: 2,
            append: false,
            target: ResolvedTarget::File(fixture.0.clone()),
        };
        let mut output = CapturedOutput::default();
        {
            let mut sink = prepare(std::slice::from_ref(&redirection), &context).unwrap();
            assert!(std::fs::read(&fixture.0).unwrap().is_empty());
            sink.write_output(
                &[Value::String("success".into())],
                &["failure".into()],
                &mut output,
            )
            .unwrap();
        }
        assert_eq!(output.stdout, format!("success{NEWLINE}").as_bytes());
        assert!(output.stderr.is_empty());
        assert_eq!(
            std::fs::read(&fixture.0).unwrap(),
            format!("failure{NEWLINE}").as_bytes()
        );
        redirection.append = true;
        {
            let mut sink = prepare(&[redirection], &context).unwrap();
            sink.write_native(&[], &[0xff], &mut output).unwrap();
        }
        assert_eq!(
            std::fs::read(&fixture.0).unwrap(),
            [format!("failure{NEWLINE}").as_bytes(), &[0xff]].concat()
        );
    }

    #[test]
    fn object_text_and_native_bytes_are_distinct() {
        let context = Context::current().unwrap();
        let mut output = CapturedOutput::default();
        let mut sink = prepare(&[], &context).unwrap();
        sink.write_output(&[Value::String("x".into()), Value::Null], &[], &mut output)
            .unwrap();
        sink.write_native(&[0xff, b'x'], b"err", &mut output)
            .unwrap();
        assert_eq!(
            output.stdout,
            [format!("x{NEWLINE}").as_bytes(), &[0xff, b'x']].concat()
        );
        assert_eq!(output.stderr, b"err");
        sink.write_output(
            &[Value::Record(BTreeMap::from([(
                "answer".into(),
                Value::Int(42),
            )]))],
            &[],
            &mut output,
        )
        .unwrap();
        assert!(String::from_utf8_lossy(&output.stdout).contains("answer"));
        assert!(sink
            .write_output(
                &[Value::Object(NativeObject::new(
                    ObjectKind::Match,
                    BTreeMap::new()
                ))],
                &[],
                &mut output,
            )
            .is_err());
    }

    #[test]
    fn merge_follows_the_final_success_destination() {
        let context = Context::current().unwrap();
        let redirections = [
            ResolvedRedirection {
                stream: 2,
                append: false,
                target: ResolvedTarget::Stream(1),
            },
            ResolvedRedirection {
                stream: 1,
                append: false,
                target: ResolvedTarget::Null,
            },
        ];
        let mut sink = prepare(&redirections, &context).unwrap();
        let mut output = CapturedOutput::default();
        sink.write_native(b"hidden", b"shown", &mut output).unwrap();
        assert!(output.stdout.is_empty());
        assert!(output.stderr.is_empty());
    }

    #[test]
    fn limit_includes_discarded_and_error_bytes() {
        let mut context = Context::current().unwrap();
        context.limits.max_output_bytes = 3;
        let mut sink = prepare(
            &[ResolvedRedirection {
                stream: 1,
                append: false,
                target: ResolvedTarget::Null,
            }],
            &context,
        )
        .unwrap();
        let mut output = CapturedOutput::default();
        assert!(sink.write_native(b"123", b"4", &mut output).is_err());
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn file_byte_quota_is_cumulative_across_chunks_without_partial_oversized_write() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        context.limits.max_output_bytes = 5;
        let mut output = CapturedOutput::default();
        {
            let mut sink = prepare(
                &[ResolvedRedirection {
                    stream: 1,
                    append: false,
                    target: ResolvedTarget::File(fixture.0.clone()),
                }],
                &context,
            )
            .unwrap();
            sink.write_native(b"123", &[], &mut output).unwrap();
            assert!(sink.write_native(b"456", &[], &mut output).is_err());
        }
        assert_eq!(std::fs::read(&fixture.0).unwrap(), b"123");
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
    }

    #[test]
    fn structured_merge_retains_raw_error_objects_until_output_boundary() {
        let context = Context::current().unwrap();
        let mut session = OutputSession::new(&context);
        let mut output = CapturedOutput::default();
        let mut sink = prepare(
            &[ResolvedRedirection {
                stream: 2,
                append: false,
                target: ResolvedTarget::Stream(1),
            }],
            &context,
        )
        .unwrap();
        let error = NativeErrorRecord::new("Write-Error", "boom");
        let (values, errors) = sink
            .collect_output(Vec::new(), vec![error.clone()], &mut session, &mut output)
            .unwrap();
        assert!(errors.is_empty());
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(values, [Value::ErrorRecord(error)]);
        assert_eq!(values[0].text().unwrap(), "boom");
        let mut host = prepare(&[], &context).unwrap();
        host.write_structured_output(&values, &[], &mut session, &mut output)
            .unwrap();
        session.finish(&mut output).unwrap();
        assert!(String::from_utf8(output.stderr)
            .unwrap()
            .contains("Write-Error: "));
        assert!(output.stdout.is_empty());
    }

    #[test]
    fn structured_error_file_is_plain_and_host_termination_bypasses_it() {
        let fixture = Fixture::new();
        let mut context = fixture.context();
        context.rendering.ansi = true;
        let mut output = CapturedOutput::default();
        let mut session = OutputSession::new(&context);
        {
            let mut sink = prepare(
                &[ResolvedRedirection {
                    stream: 2,
                    append: false,
                    target: ResolvedTarget::File(fixture.0.clone()),
                }],
                &context,
            )
            .unwrap();
            sink.write_structured_output(
                &[],
                &[NativeErrorRecord::new("Write-Error", "boom")],
                &mut session,
                &mut output,
            )
            .unwrap();
            let mut stop = NativeErrorRecord::new("Write-Error", "stop");
            stop.host_terminating = true;
            sink.write_structured_output(&[], &[stop], &mut session, &mut output)
                .unwrap();
        }
        assert_eq!(
            std::fs::read(&fixture.0).unwrap(),
            format!("Write-Error: boom{NEWLINE}").as_bytes()
        );
        assert_eq!(
            output.stderr,
            format!("\x1b[31;1mWrite-Error: \x1b[31;1mstop\x1b[0m{NEWLINE}").as_bytes()
        );
    }
}
