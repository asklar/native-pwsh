// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use std::collections::VecDeque;
use std::io::Read;
use std::thread::JoinHandle;

pub(crate) struct Invocation {
    pub name: String,
    pub arguments: Vec<String>,
}

pub(crate) struct Chunk {
    pub stream: Stream,
    pub bytes: Vec<u8>,
    eof: bool,
}

enum ReadEvent {
    Data(Chunk),
    Pending,
    Closed,
}

#[derive(Clone, Copy)]
pub(crate) struct Completion {
    pub last_exit: i32,
    pub success: bool,
}

pub(crate) struct NativePipeline {
    children: Vec<ManagedChild>,
    receiver: Option<mpsc::Receiver<Result<Chunk, EngineError>>>,
    readers: Vec<JoinHandle<()>>,
    writer: Option<JoinHandle<Result<(), EngineError>>>,
    input: Option<SyncSender<Vec<u8>>>,
    input_ready: Option<mpsc::Receiver<()>>,
    completion: Option<Completion>,
    bytes: usize,
    meter_raw: bool,
    prefix_next: usize,
    prefix: Option<Completion>,
    prefix_reported: usize,
    #[cfg(windows)]
    console: Option<super::console_mode::ConsoleModeGuard>,
}

impl NativePipeline {
    pub(crate) fn start(
        commands: &[Invocation],
        input: Option<Vec<u8>>,
        context: &Context,
        inherit_final_stdout: bool,
    ) -> Result<Self, EngineError> {
        Self::start_inner(commands, input, context, inherit_final_stdout, false)
    }

    pub(crate) fn start_stream(
        commands: &[Invocation],
        context: &Context,
        inherit_final_stdout: bool,
    ) -> Result<Self, EngineError> {
        Self::start_inner(commands, None, context, inherit_final_stdout, true)
    }

    fn start_inner(
        commands: &[Invocation],
        input: Option<Vec<u8>>,
        context: &Context,
        inherit_final_stdout: bool,
        streamed_input: bool,
    ) -> Result<Self, EngineError> {
        context.check_cancelled()?;
        if commands.is_empty() || commands.len() > context.limits.max_depth.min(64) {
            return Err(EngineError::new("native pipeline stage limit exceeded"));
        }
        let paths = commands
            .iter()
            .map(|command| {
                if command
                    .arguments
                    .iter()
                    .any(|arg| arg.contains(['"', '\0']))
                {
                    return Err(EngineError::new(
                        "unsupported native pipeline argument quoting",
                    ));
                }
                resolve_executable(&command.name, context)
                    .map_err(|why| EngineError::new(why.reason))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (sender, receiver) = mpsc::sync_channel(8);
        let mut pipeline = Self {
            children: Vec::new(),
            receiver: Some(receiver),
            readers: Vec::new(),
            writer: None,
            input: None,
            input_ready: None,
            completion: None,
            bytes: 0,
            meter_raw: true,
            prefix_next: 0,
            prefix: None,
            prefix_reported: 0,
            #[cfg(windows)]
            console: if context.native_console {
                Some(super::console_mode::ConsoleModeGuard::capture()?)
            } else {
                None
            },
        };
        let mut upstream = None;
        let mut input = input;
        for (index, (invocation, path)) in commands.iter().zip(paths).enumerate() {
            context.check_cancelled()?;
            let last = index + 1 == commands.len();
            let mut command = super::command(&path, context);
            command.args(&invocation.arguments);
            if let Some(stdout) = upstream.take() {
                command.stdin(Stdio::from(stdout));
            } else if input.is_some() || (index == 0 && streamed_input) {
                command.stdin(Stdio::piped());
            }
            command.stdout(if last && inherit_final_stdout {
                Stdio::inherit()
            } else {
                Stdio::piped()
            });
            command.stderr(if context.native_console {
                Stdio::inherit()
            } else {
                Stdio::piped()
            });
            let mut child = ManagedChild::spawn(&mut command)?;
            if index == 0 {
                if streamed_input {
                    use std::io::Write;
                    let mut stdin = child
                        .child
                        .stdin
                        .take()
                        .ok_or_else(|| EngineError::new("native stdin pipe unavailable"))?;
                    let (send, receive) = mpsc::sync_channel::<Vec<u8>>(1);
                    let (ready, ready_receiver) = mpsc::sync_channel(1);
                    pipeline.input = Some(send);
                    pipeline.input_ready = Some(ready_receiver);
                    pipeline.writer = Some(
                        std::thread::Builder::new()
                            .name("native-pipeline-stream-stdin".into())
                            .spawn(move || {
                                while let Ok(bytes) = receive.recv() {
                                    let _ = ready.try_send(());
                                    match stdin.write_all(&bytes) {
                                        Ok(()) => {}
                                        Err(error)
                                            if error.kind() == std::io::ErrorKind::BrokenPipe =>
                                        {
                                            return Ok(());
                                        }
                                        Err(error) => return Err(error.into()),
                                    }
                                }
                                Ok(())
                            })?,
                    );
                } else if let Some(input) = input.take() {
                    let stdin = child
                        .child
                        .stdin
                        .take()
                        .ok_or_else(|| EngineError::new("native stdin pipe unavailable"))?;
                    pipeline.writer = Some(
                        std::thread::Builder::new()
                            .name("native-pipeline-stdin".into())
                            .spawn(move || super::native_stdin(stdin, &input))?,
                    );
                }
            }
            if let Some(stderr) = child.child.stderr.take() {
                pipeline
                    .readers
                    .push(read_pipe(stderr, Stream::Error, sender.clone())?);
            }
            if let Some(stdout) = child.child.stdout.take() {
                if last {
                    pipeline
                        .readers
                        .push(read_pipe(stdout, Stream::Output, sender.clone())?);
                } else {
                    upstream = Some(stdout);
                }
            }
            pipeline.children.push(child);
        }
        drop(sender);
        Ok(pipeline)
    }

    pub(crate) fn enable_streaming(&mut self) {
        self.meter_raw = false;
    }

    pub(crate) fn close_input(&mut self) {
        self.input.take();
    }

    pub(crate) fn drain_output(
        &mut self,
        context: &Context,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        use std::sync::mpsc::TryRecvError;
        for _ in 0..8 {
            context.check_cancelled()?;
            match self
                .receiver
                .as_ref()
                .ok_or_else(|| EngineError::new("native pipeline is closed"))?
                .try_recv()
            {
                Ok(chunk) => {
                    let chunk = self.account_chunk(chunk?, context.limits.max_output_bytes)?;
                    output.write(chunk.stream, &chunk.bytes)?;
                }
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        Ok(())
    }

    pub(crate) fn write_input(
        &mut self,
        bytes: &[u8],
        context: &Context,
        output: &mut dyn Output,
    ) -> Result<(), EngineError> {
        use std::sync::mpsc::TrySendError;
        for bytes in bytes.chunks(8192) {
            let mut pending = bytes.to_vec();
            loop {
                context.check_cancelled()?;
                self.drain_output(context, output)?;
                let Some(sender) = &self.input else {
                    // PowerShell drains upstream after an application closes stdin.
                    return Ok(());
                };
                match sender.try_send(pending) {
                    Ok(()) => break,
                    Err(TrySendError::Disconnected(_)) => {
                        self.input.take();
                        return Ok(());
                    }
                    Err(TrySendError::Full(bytes)) => pending = bytes,
                }
                if let Some(ready) = &self.input_ready {
                    match ready.recv_timeout(Duration::from_millis(20)) {
                        Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => {
                            self.input.take();
                            return Ok(());
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn account_chunk(&mut self, chunk: Chunk, maximum: usize) -> Result<Chunk, EngineError> {
        if chunk.bytes.len() > maximum {
            return Err(EngineError::new(
                "native pipeline output chunk byte limit exceeded",
            ));
        }
        if self.meter_raw {
            self.bytes = self
                .bytes
                .checked_add(chunk.bytes.len())
                .filter(|bytes| *bytes <= maximum)
                .ok_or_else(|| EngineError::new("native pipeline output byte limit exceeded"))?;
        }
        Ok(chunk)
    }

    pub(crate) fn next(&mut self, context: &Context) -> Result<Option<Chunk>, EngineError> {
        loop {
            match self.poll(context)? {
                ReadEvent::Data(chunk) => return Ok(Some(chunk)),
                ReadEvent::Closed => return Ok(None),
                ReadEvent::Pending => {}
            }
        }
    }

    fn poll(&mut self, context: &Context) -> Result<ReadEvent, EngineError> {
        context.check_cancelled()?;
        match self
            .receiver
            .as_ref()
            .ok_or_else(|| EngineError::new("native pipeline is closed"))?
            .recv_timeout(Duration::from_millis(20))
        {
            Ok(chunk) => {
                let chunk = self.account_chunk(chunk?, context.limits.max_output_bytes)?;
                Ok(ReadEvent::Data(chunk))
            }
            Err(RecvTimeoutError::Disconnected) => Ok(ReadEvent::Closed),
            Err(RecvTimeoutError::Timeout) => Ok(ReadEvent::Pending),
        }
    }

    pub(crate) fn finish(&mut self, context: &Context) -> Result<Completion, EngineError> {
        self.finish_with(context, || Ok(()))
    }

    fn finish_with(
        &mut self,
        context: &Context,
        mut idle: impl FnMut() -> Result<(), EngineError>,
    ) -> Result<Completion, EngineError> {
        self.close_input();
        if let Some(completion) = self.completion {
            return Ok(completion);
        }
        let mut completion = Completion {
            last_exit: 0,
            success: true,
        };
        for child in &mut self.children {
            let status = child.wait_with(context, &mut idle)?;
            let code = super::exit_code(status)?;
            completion.last_exit = code;
            completion.success &= code == 0;
        }
        self.join()?;
        #[cfg(windows)]
        if let Some(console) = self.console.take() {
            console.restore()?;
        }
        self.completion = Some(completion);
        Ok(completion)
    }

    fn prefix_completion(&mut self) -> Result<Option<Completion>, EngineError> {
        while self.prefix_next + 1 < self.children.len() {
            let Some(status) = self.children[self.prefix_next].child.try_wait()? else {
                break;
            };
            let code = super::exit_code(status)?;
            let success = self.prefix.is_none_or(|prefix| prefix.success) && code == 0;
            self.prefix = Some(Completion {
                last_exit: code,
                success,
            });
            self.prefix_next += 1;
        }
        if self.prefix_next != self.prefix_reported {
            self.prefix_reported = self.prefix_next;
            Ok(self.prefix)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn stop(&mut self) -> Result<Option<Completion>, EngineError> {
        self.close_input();
        let completed = self.prefix_completion()?;
        for child in &mut self.children {
            child.terminate();
        }
        self.receiver.take();
        for child in &mut self.children {
            if !child.completed {
                child.child.wait()?;
                child.completed = true;
            }
        }
        self.join()?;
        #[cfg(windows)]
        if let Some(console) = self.console.take() {
            console.restore()?;
        }
        Ok(completed)
    }

    fn stop_selected(
        &mut self,
        context: &Context,
        output: &mut dyn Output,
    ) -> Result<Option<Completion>, EngineError> {
        // PowerShell completes native prefixes before stopping the native stage
        // connected to an early-stopping cmdlet. Drain discarded bytes boundedly.
        while self.prefix_next + 1 < self.children.len() {
            context.check_cancelled()?;
            self.prefix_completion()?;
            if self.prefix_next + 1 == self.children.len() {
                break;
            }
            match self
                .receiver
                .as_ref()
                .unwrap()
                .recv_timeout(Duration::from_millis(20))
            {
                Ok(chunk) => {
                    let chunk = chunk?;
                    if chunk.stream == Stream::Error {
                        output.write(Stream::Error, &chunk.bytes)?;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.children[self.prefix_next].wait(context)?;
                }
            }
        }
        let completed = self.prefix;
        for child in &mut self.children {
            child.terminate();
        }
        for child in &mut self.children {
            if !child.completed {
                child.child.wait()?;
                child.completed = true;
            }
        }
        while let Some(chunk) = self.next(context)? {
            if chunk.stream == Stream::Error {
                output.write(Stream::Error, &chunk.bytes)?;
            }
        }
        self.join()?;
        #[cfg(windows)]
        if let Some(console) = self.console.take() {
            console.restore()?;
        }
        Ok(completed)
    }

    fn join(&mut self) -> Result<(), EngineError> {
        self.close_input();
        self.receiver.take();
        for reader in self.readers.drain(..) {
            reader
                .join()
                .map_err(|_| EngineError::new("native pipeline reader panicked"))?;
        }
        if let Some(writer) = self.writer.take() {
            writer
                .join()
                .map_err(|_| EngineError::new("native pipeline writer panicked"))??;
        }
        Ok(())
    }
}

impl Drop for NativePipeline {
    fn drop(&mut self) {
        if self.completion.is_none() {
            if let Err(error) = self.stop() {
                eprintln!("native pipeline cleanup failed: {error}");
            }
        }
    }
}

fn read_pipe(
    mut pipe: impl Read + Send + 'static,
    stream: Stream,
    sender: SyncSender<Result<Chunk, EngineError>>,
) -> Result<JoinHandle<()>, EngineError> {
    Ok(std::thread::Builder::new()
        .name("native-pipeline-reader".into())
        .spawn(move || {
            let mut buffer = [0; 8192];
            loop {
                let chunk = match pipe.read(&mut buffer) {
                    Ok(0) => {
                        let _ = sender.send(Ok(Chunk {
                            stream,
                            bytes: Vec::new(),
                            eof: true,
                        }));
                        return;
                    }
                    Ok(count) => Ok(Chunk {
                        stream,
                        bytes: buffer[..count].to_vec(),
                        eof: false,
                    }),
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(error) => Err(error.into()),
                };
                let failed = chunk.is_err();
                if sender.send(chunk).is_err() || failed {
                    return;
                }
            }
        })?)
}

pub(crate) fn validate_text_profile() -> Result<(), EngineError> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetConsoleOutputCP() -> u32;
        }
        // SAFETY: this only queries the attached console; zero denotes no console.
        let codepage = unsafe { GetConsoleOutputCP() };
        if !matches!(codepage, 0 | 65001) {
            return Err(EngineError::new(format!(
                "native string pipelines require the qualified UTF-8 console profile (console code page {codepage})"
            )));
        }
    }
    Ok(())
}

pub(crate) enum LineEvent {
    Output(String),
    Error(Vec<u8>),
    Complete(Completion),
    Progress(Completion),
}

pub(crate) struct NativeLines {
    pipeline: NativePipeline,
    output: Decoder,
    active: bool,
    eof: bool,
    output_eof: bool,
    first: bool,
    prefix_output: VecDeque<Chunk>,
    prefix_bytes: usize,
}

impl NativeLines {
    pub(crate) fn new(mut pipeline: NativePipeline) -> Self {
        pipeline.meter_raw = false;
        Self {
            pipeline,
            output: Decoder::default(),
            active: false,
            eof: false,
            output_eof: false,
            first: true,
            prefix_output: VecDeque::new(),
            prefix_bytes: 0,
        }
    }

    pub(crate) fn next_with(
        &mut self,
        context: &Context,
        mut idle: impl FnMut() -> Result<(), EngineError>,
    ) -> Result<LineEvent, EngineError> {
        loop {
            context.check_cancelled()?;
            idle()?;
            if let Some(completion) = self.pipeline.prefix_completion()? {
                return Ok(LineEvent::Progress(completion));
            }
            let prefix_ready = self.pipeline.prefix_next + 1 == self.pipeline.children.len();
            if prefix_ready && self.active {
                if let Some(line) = self
                    .output
                    .line(self.output_eof, context.limits.max_output_bytes)?
                {
                    if self.first && line == "#< CLIXML" {
                        return Err(EngineError::new("native CLIXML output requires a serialization adapter; native work will not be replayed"));
                    }
                    self.first = false;
                    return Ok(LineEvent::Output(line));
                }
                self.active = false;
            }
            if prefix_ready && self.eof && self.prefix_output.is_empty() {
                if !self.output_eof {
                    self.output_eof = true;
                    self.active = true;
                    continue;
                }
                return self
                    .pipeline
                    .finish_with(context, &mut idle)
                    .map(LineEvent::Complete);
            }
            let event = if prefix_ready && !self.prefix_output.is_empty() {
                let chunk = self.prefix_output.pop_front().unwrap();
                self.prefix_bytes -= chunk.bytes.len();
                ReadEvent::Data(chunk)
            } else {
                self.pipeline.poll(context)?
            };
            match event {
                ReadEvent::Data(chunk) => {
                    match chunk.stream {
                        Stream::Output => {
                            if !prefix_ready {
                                // Complete earlier native stages before exposing the final
                                // stage's records/status to cmdlets, as PowerShell does.
                                self.prefix_bytes = self
                                    .prefix_bytes
                                    .checked_add(chunk.bytes.len())
                                    .filter(|bytes| *bytes <= context.limits.max_output_bytes)
                                    .ok_or_else(|| {
                                        EngineError::new(
                                            "native pipeline prefix buffer byte limit exceeded",
                                        )
                                    })?;
                                self.prefix_output.push_back(chunk);
                                continue;
                            }
                            if chunk.eof {
                                self.output_eof = true;
                            } else {
                                self.output.feed(&chunk.bytes);
                            }
                        }
                        Stream::Error => {
                            if chunk.eof {
                                continue;
                            }
                            return Ok(LineEvent::Error(chunk.bytes));
                        }
                    }
                    self.active = true;
                }
                ReadEvent::Closed => {
                    self.eof = true;
                    if !prefix_ready {
                        self.pipeline.children[self.pipeline.prefix_next]
                            .wait_with(context, &mut idle)?;
                    }
                }
                ReadEvent::Pending => {}
            }
        }
    }

    pub(crate) fn stop(
        &mut self,
        context: &Context,
        output: &mut dyn Output,
    ) -> Result<Option<Completion>, EngineError> {
        self.pipeline.stop_selected(context, output)
    }
}

#[derive(Default)]
struct Decoder {
    bytes: Vec<u8>,
    cursor: usize,
    text: String,
    skip_lf: bool,
}

impl Decoder {
    fn feed(&mut self, bytes: &[u8]) {
        self.bytes.drain(..self.cursor);
        self.cursor = 0;
        self.bytes.extend_from_slice(bytes);
    }

    fn character(&mut self, eof: bool) -> Option<char> {
        let bytes = &self.bytes[self.cursor..];
        if bytes.is_empty() {
            return None;
        }
        let need = match bytes[0] {
            0..=0x7f => 1,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        let slice = &bytes[..bytes.len().min(need)];
        match std::str::from_utf8(slice) {
            Ok(text) => {
                let ch = text.chars().next().unwrap();
                self.cursor += ch.len_utf8();
                Some(ch)
            }
            Err(error) => match error.error_len() {
                Some(count) => {
                    self.cursor += count;
                    Some('\u{fffd}')
                }
                None if eof => {
                    self.cursor += slice.len();
                    None
                }
                None => None,
            },
        }
    }

    fn line(&mut self, eof: bool, maximum: usize) -> Result<Option<String>, EngineError> {
        while let Some(ch) = self.character(eof) {
            if self.skip_lf {
                self.skip_lf = false;
                if ch == '\n' {
                    continue;
                }
            }
            if matches!(ch, '\r' | '\n') {
                self.skip_lf = ch == '\r';
                return Ok(Some(std::mem::take(&mut self.text)));
            }
            if ch.len_utf8() > maximum.saturating_sub(self.text.len()) {
                return Err(EngineError::new("native pipeline line byte limit exceeded"));
            }
            self.text.push(ch);
        }
        if eof && !self.text.is_empty() {
            Ok(Some(std::mem::take(&mut self.text)))
        } else {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn decode(bytes: &[u8], chunk: usize) -> Vec<String> {
        let mut decoder = Decoder::default();
        let mut lines = Vec::new();
        for bytes in bytes.chunks(chunk) {
            decoder.feed(bytes);
            while let Some(line) = decoder.line(false, 1024).unwrap() {
                lines.push(line);
            }
        }
        while let Some(line) = decoder.line(true, 1024).unwrap() {
            lines.push(line);
        }
        lines
    }
    #[test]
    fn native_decoder_preserves_bom_and_utf8_across_every_chunk_boundary() {
        let input = "\u{feff}one\r\n\r\n雪-🦀\nlast\r";
        for chunk in 1..=input.len() {
            assert_eq!(
                decode(input.as_bytes(), chunk),
                ["\u{feff}one", "", "雪-🦀", "last"],
                "chunk {chunk}"
            );
        }
    }
    #[test]
    fn native_decoder_matches_replacement_and_unflushed_trailing_sequence_behavior() {
        for chunk in 1..=5 {
            assert_eq!(
                decode(&[0xff, b'a', b'\n', 0xf0, 0x9f], chunk),
                ["\u{fffd}a"]
            );
        }
        assert!(decode(b"", 1).is_empty());
        assert_eq!(decode(b"\n\nx", 1), ["", "", "x"]);
    }
    #[test]
    fn native_decoder_bounds_a_line_without_consuming_the_next_record_eagerly() {
        let mut decoder = Decoder::default();
        decoder.feed(b"first\n1234567890123456789");
        assert_eq!(decoder.line(false, 8).unwrap().as_deref(), Some("first"));
        assert!(decoder.line(false, 8).is_err());
    }
}
