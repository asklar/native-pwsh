// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;
use spill::{Cursor, Row, Sorter, Workspace};

struct Frame {
    output: Cursor,
    children: Cursor,
    depth: usize,
    output_done: bool,
}

pub(super) struct Traversal {
    args: BoundArgs,
    root: PathBuf,
    initial: Option<PathBuf>,
    frames: Vec<Frame>,
    collator: ListingCollator,
    filter: Option<FilterPattern>,
    budget: ListingBudget,
    visited: usize,
    errors: std::vec::IntoIter<String>,
    base_bytes: usize,
    workspace: std::sync::Arc<Workspace>,
}

impl Traversal {
    pub fn new(
        args: BoundArgs,
        root: PathBuf,
        context: &Context,
        mut budget: ListingBudget,
    ) -> Result<Self, EngineError> {
        budget.shell_stream = true;
        budget.pattern.shell_stream = true;
        let filter = args
            .get("filter")
            .map(scalar_string)
            .transpose()?
            .map(|pattern| FilterPattern::parse(&pattern, &mut budget))
            .transpose()?;
        let base_bytes = budget.retained;
        let workspace = Workspace::new(context, &root)?;
        Ok(Self {
            args,
            root: root.clone(),
            initial: Some(root),
            frames: Vec::new(),
            collator: listing_profile(context)?,
            filter,
            budget,
            visited: 0,
            errors: Vec::new().into_iter(),
            base_bytes,
            workspace,
        })
    }

    fn row(&mut self, path: PathBuf, metadata: Metadata) -> Result<Row, EngineError> {
        #[cfg(windows)]
        let attributes = {
            use std::os::windows::fs::MetadataExt;
            metadata.file_attributes()
        };
        #[cfg(not(windows))]
        let attributes = 0;
        let before = self.budget.retained;
        let key = self
            .collator
            .sort_key(file_name(&path)?, &mut self.budget)?;
        self.budget.retained = before;
        Ok(Row {
            directory: is_directory(&metadata),
            link: is_link(&metadata),
            selected: selected(&metadata, &self.args, &path),
            traverse: is_directory(&metadata) && !is_link(&metadata),
            attributes,
            length: metadata.len(),
            modified: metadata.modified().map_err(|error| error.to_string()),
            path,
            key,
            order: self.visited,
        })
    }

    fn error(
        &mut self,
        output: &mut CommandOutput,
        path: &Path,
        error: io::Error,
        context: &Context,
    ) -> Result<(), EngineError> {
        listing_error(output, path, error, context, &mut self.budget)
    }

    fn load(&mut self, path: &Path, depth: usize, context: &Context) -> Result<(), EngineError> {
        context.check_cancelled()?;
        let mut errors = CommandOutput::default();
        let metadata = match fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.error(&mut errors, path, error, context)?;
                self.errors = errors.errors.into_iter();
                return Ok(());
            }
        };
        if is_link(&metadata) {
            return Err(EngineError::new(
                "enumeration of a reparse-point root requires pwsh",
            ));
        }
        let iterator = match fs::read_dir(path) {
            Ok(iterator) => iterator,
            Err(error) => {
                self.error(&mut errors, path, error, context)?;
                self.errors = errors.errors.into_iter();
                return Ok(());
            }
        };
        // Retained cursors share half the allowance. Leave room for both
        // active sorters, merge heads, encoding buffers and the emitter.
        let limit = context.limits.max_output_bytes / 16;
        let mut output = Sorter::new(limit, false, self.workspace.clone());
        let mut children = Sorter::new(limit, !self.args.flag("name"), self.workspace.clone());
        for entry in iterator {
            context.check_cancelled()?;
            self.visited = self
                .visited
                .checked_add(1)
                .ok_or_else(|| EngineError::new("filesystem discovery index overflow"))?;
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    self.error(&mut errors, path, error, context)?;
                    continue;
                }
            };
            if self.workspace.owns(&entry.path())? {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) => {
                    self.error(&mut errors, &entry.path(), error, context)?;
                    continue;
                }
            };
            if !self.args.flag("force")
                && !self.args.flag("hidden")
                && hidden(&metadata, Path::new(&entry.file_name()))
            {
                continue;
            }
            if descend(&self.args, depth)
                && is_directory(&metadata)
                && is_link(&metadata)
                && (self.args.flag("name") || !metadata.file_type().is_symlink())
            {
                return Err(EngineError::new(
                    "recursive Name or unqualified reparse-point traversal requires pwsh",
                ));
            }
            let row = self.row(entry.path(), metadata)?;
            if row.traverse && descend(&self.args, depth) {
                children.push(row.clone(), context)?;
            }
            if row.selected
                && self
                    .filter
                    .as_ref()
                    .map(|filter| filter.matches(file_name(&row.path)?))
                    .transpose()?
                    .unwrap_or(true)
            {
                output.push(row, context)?;
            }
        }
        self.frames.push(Frame {
            output: output.finish(context)?,
            children: children.finish(context)?,
            depth,
            output_done: false,
        });
        self.errors = errors.errors.into_iter();
        Ok(())
    }

    fn event(&self, row: Row, context: &Context) -> Result<EntryEvent, EngineError> {
        let name =
            if recursive(&self.args) && row.path != self.root {
                path_text(row.path.strip_prefix(&self.root).map_err(|_| {
                    EngineError::new("filesystem result escaped its enumeration root")
                })?)?
            } else {
                file_name(&row.path)?
            }
            .to_owned();
        let mut budget = ListingBudget::new(context);
        reserve_listing_result(&row.path, &self.args, &mut budget)?;
        budget.reserve(name.len())?;
        Ok(EntryEvent::Snapshot(row, name))
    }

    pub fn next(&mut self, context: &Context) -> Result<Option<EntryEvent>, EngineError> {
        context.check_cancelled()?;
        // Errors from the preceding directory are consumed before another load.
        if self.errors.len() == 0 {
            self.budget.retained = self.base_bytes;
        }
        if let Some(path) = self.initial.take() {
            match fs::symlink_metadata(&path) {
                Ok(metadata) if is_directory(&metadata) => self.load(&path, 0, context)?,
                Ok(metadata) if selected(&metadata, &self.args, &path) => {
                    let row = self.row(path, metadata)?;
                    return self.event(row, context).map(Some);
                }
                Ok(_) => return Ok(None),
                Err(error) => {
                    let mut errors = CommandOutput::default();
                    self.error(&mut errors, &path, error, context)?;
                    self.errors = errors.errors.into_iter();
                }
            }
        }
        loop {
            context.check_cancelled()?;
            if let Some(error) = self.errors.next() {
                return Ok(Some(EntryEvent::Error(error)));
            }
            let Some(frame) = self.frames.last_mut() else {
                self.workspace.finish()?;
                return Ok(None);
            };
            if !frame.output_done {
                if let Some(row) = frame.output.next(context)? {
                    return self.event(row, context).map(Some);
                }
                frame.output_done = true;
            }
            if let Some(row) = frame.children.next(context)? {
                let depth = frame
                    .depth
                    .checked_add(1)
                    .ok_or_else(|| EngineError::new("filesystem traversal depth overflow"))?;
                frame.children.suspend();
                let limit = context.limits.max_output_bytes / 16;
                let required = limit * 4;
                if self.workspace.available() < required {
                    for ancestor in &mut self.frames {
                        ancestor
                            .children
                            .spill_remaining(context, limit, &self.workspace)?;
                        if self.workspace.available() >= required {
                            break;
                        }
                    }
                }
                self.load(&row.path, depth, context)?;
                continue;
            }
            self.frames.pop();
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "native-pwsh-memory-traversal-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn context(&self, tree: &Path) -> Context {
            let mut context = Context::from_snapshot(tree.into(), std::env::vars_os().collect());
            context.shell_filesystem_streaming = true;
            context
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    fn recurse() -> BoundArgs {
        BoundArgs {
            named: BTreeMap::from([("recurse".into(), Value::Bool(true))]),
            ..BoundArgs::default()
        }
    }

    #[test]
    fn ordinary_recursive_tree_stays_in_memory_and_releases_cursors_on_drop() {
        let fixture = Fixture::new();
        let tree = fixture.0.join("tree");
        fs::create_dir(&tree).unwrap();
        for directory in 0..16 {
            let path = tree.join(format!("d{directory:02}"));
            fs::create_dir(&path).unwrap();
            for file in 0..32 {
                fs::write(path.join(format!("f{file:02}.txt")), b"x").unwrap();
            }
        }
        let blocked_temp = fixture.0.join("not-a-directory");
        fs::write(&blocked_temp, b"owned").unwrap();
        let mut context = fixture.context(&tree);
        context.set_env("TMP", Some(blocked_temp.into_os_string()));
        for stop_early in [false, true] {
            let mut traversal = Traversal::new(
                recurse(),
                tree.clone(),
                &context,
                ListingBudget::new(&context),
            )
            .unwrap();
            let workspace = traversal.workspace.clone();
            let mut count = 0;
            while traversal.next(&context).unwrap().is_some() {
                count += 1;
                assert!(
                    !workspace.path.exists(),
                    "small trees must not create scratch"
                );
                if stop_early && count == 18 {
                    break;
                }
            }
            assert_eq!(count, if stop_early { 18 } else { 16 + 512 });
            drop(traversal);
            assert_eq!(workspace.available(), context.limits.max_output_bytes / 2);
            assert!(!workspace.path.exists());
        }
    }

    #[test]
    fn aggregate_ancestor_pressure_spills_without_exceeding_shared_cursor_budget() {
        let fixture = Fixture::new();
        let tree = fixture.0.join("tree");
        fs::create_dir(&tree).unwrap();
        let temporary = fixture.0.join("scratch");
        fs::create_dir(&temporary).unwrap();
        let mut parent = tree.clone();
        for _ in 0..32 {
            for name in ["0", "1", "2"] {
                fs::create_dir(parent.join(name)).unwrap();
            }
            parent = parent.join("0");
        }
        let mut context = fixture.context(&tree);
        context.limits.max_output_bytes = 256 * 1024;
        context.set_env("TMP", Some(temporary.clone().into_os_string()));
        let mut traversal =
            Traversal::new(recurse(), tree, &context, ListingBudget::new(&context)).unwrap();
        let mut saw_spill = false;
        let mut count = 0;
        while traversal.next(&context).unwrap().is_some() {
            saw_spill |= traversal.workspace.path.exists();
            assert!(traversal.workspace.available() <= context.limits.max_output_bytes / 2);
            count += 1;
        }
        assert_eq!(count, 96);
        assert!(
            saw_spill,
            "small directories must spill under aggregate ancestor pressure"
        );
        assert_eq!(
            traversal.workspace.available(),
            context.limits.max_output_bytes / 2
        );
        assert!(!traversal.workspace.path.exists());
        assert_eq!(fs::read_dir(temporary).unwrap().count(), 0);
    }

    #[test]
    fn listing_temp_directory_excludes_only_its_own_scratch_workspace() {
        let parent = std::env::temp_dir();
        let root = parent.join(format!(
            "native-pwsh-own-spill-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir(&root).unwrap();
        struct Owned(PathBuf);
        impl Drop for Owned {
            fn drop(&mut self) {
                fs::remove_dir_all(&self.0).unwrap();
            }
        }
        let owned = Owned(root);
        let mut context = Context::from_snapshot(owned.0.clone(), std::env::vars_os().collect());
        context.shell_filesystem_streaming = true;
        context.limits.max_output_bytes = 64 * 1024;
        context.set_env("TMP", Some(owned.0.clone().into_os_string()));
        for index in 0..40 {
            fs::write(owned.0.join(format!("file-{index:03}.txt")), b"x").unwrap();
        }
        // Model a drive/TEMP-root listing where no temporary location is outside
        // the source. The chosen workspace must never become a provider result.
        let mut traversal = Traversal::new(
            BoundArgs::default(),
            owned.0.clone(),
            &context,
            ListingBudget::new(&context),
        )
        .unwrap();
        traversal.workspace = Workspace::new(&context, &parent).unwrap();
        assert!(traversal.workspace.path.starts_with(&owned.0));
        let mut names = Vec::new();
        while let Some(event) = traversal.next(&context).unwrap() {
            match event {
                EntryEvent::Snapshot(_, name) => names.push(name),
                _ => panic!("unexpected own-workspace enumeration result"),
            }
        }
        assert_eq!(names.len(), 40);
        assert!(names.iter().all(|name| name.starts_with("file-")));
        assert!(!traversal.workspace.path.exists());
        assert_eq!(fs::read_dir(&owned.0).unwrap().count(), 40);
    }
}
