// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

use super::*;

fn row(order: usize) -> Row {
    Row {
        path: PathBuf::from(format!("C:\\fixture\\file-{order:04}.txt")),
        key: vec![(order % 7) as u8],
        order,
        directory: order.is_multiple_of(5),
        link: false,
        selected: true,
        traverse: order.is_multiple_of(5),
        attributes: if order.is_multiple_of(5) { 16 } else { 32 },
        length: order as u64,
        modified: Ok(UNIX_EPOCH - Duration::new(1, 123)),
    }
}

#[test]
fn memory_cursor_reclaims_consumed_rows_allocation_and_early_drop() {
    let context = Context::current().unwrap();
    let workspace = Workspace::new(&context, Path::new("C:\\fixture")).unwrap();
    let mut sorter = Sorter::new(4096, true, workspace.clone());
    for order in 0..3 {
        sorter.push(row(order), &context).unwrap();
    }
    let mut cursor = sorter.finish(&context).unwrap();
    assert!(matches!(cursor, Cursor::Memory(_)));
    let retained = workspace.retained.load(Ordering::Relaxed);
    let item = cursor.next(&context).unwrap().unwrap();
    assert_eq!(
        workspace.retained.load(Ordering::Relaxed),
        retained - item.bytes()
    );
    drop(item);
    cursor.next(&context).unwrap().unwrap();
    cursor.next(&context).unwrap().unwrap();
    assert!(matches!(cursor, Cursor::Empty));
    assert_eq!(workspace.retained.load(Ordering::Relaxed), 0);
    assert!(!workspace.path.exists());

    let mut sorter = Sorter::new(4096, true, workspace.clone());
    sorter.push(row(0), &context).unwrap();
    let cursor = sorter.finish(&context).unwrap();
    assert!(workspace.retained.load(Ordering::Relaxed) > 0);
    drop(cursor);
    assert_eq!(workspace.retained.load(Ordering::Relaxed), 0);
}

#[test]
fn cursors_share_a_finite_memory_budget_and_release_it_for_later_directories() {
    let mut context = Context::current().unwrap();
    context.limits.max_output_bytes = 32 * 1024;
    let workspace = Workspace::new(&context, Path::new("C:\\fixture")).unwrap();
    let mut cursors = Vec::new();
    let mut saw_disk = false;
    for _ in 0..12 {
        let mut sorter = Sorter::new(4096, true, workspace.clone());
        for order in 0..3 {
            sorter.push(row(order), &context).unwrap();
        }
        let cursor = sorter.finish(&context).unwrap();
        saw_disk |= matches!(cursor, Cursor::Disk(_));
        assert!(workspace.retained.load(Ordering::Relaxed) <= workspace.memory_limit);
        cursors.push(cursor);
    }
    assert!(saw_disk, "aggregate cursor pressure must trigger a spill");
    drop(cursors);
    assert_eq!(workspace.retained.load(Ordering::Relaxed), 0);
    let mut sorter = Sorter::new(4096, true, workspace.clone());
    sorter.push(row(0), &context).unwrap();
    assert!(matches!(
        sorter.finish(&context).unwrap(),
        Cursor::Memory(_)
    ));
    workspace.finish().unwrap();
    assert!(!workspace.path.exists());
}

#[test]
fn forced_binary_merge_preserves_stable_keys_discovery_and_snapshot_metadata() {
    let context = Context::current().unwrap();
    for discovery in [false, true] {
        let workspace = Workspace::new(&context, Path::new("C:\\fixture")).unwrap();
        let path = workspace.path.clone();
        let mut sorter = Sorter::new(4096, discovery, workspace.clone());
        let mut expected = Vec::new();
        for order in (0..160).rev() {
            let row = row(order);
            expected.push(row.clone());
            sorter.push(row, &context).unwrap();
            assert!(sorter.bytes <= 4096);
            assert!(sorter.runs.len() <= usize::BITS as usize);
        }
        if discovery {
            expected.sort_by_key(|row| row.order);
        } else {
            expected.sort_by_key(|row| (!row.directory, row.key.clone(), row.order));
        }
        let mut cursor = sorter.finish(&context).unwrap();
        assert!(
            matches!(cursor, Cursor::Disk(_)),
            "fixture must force external merging"
        );
        let mut actual = Vec::new();
        while let Some(row) = cursor.next(&context).unwrap() {
            assert_eq!(row.modified, Ok(UNIX_EPOCH - Duration::new(1, 123)));
            assert_eq!(row.length, row.order as u64);
            actual.push(row.order);
        }
        assert_eq!(
            actual,
            expected.iter().map(|row| row.order).collect::<Vec<_>>()
        );
        assert_eq!(
            fs::read_dir(&path).unwrap().count(),
            0,
            "EOF removes final run"
        );
        drop((cursor, workspace));
        assert!(!path.exists());
    }
}

#[test]
fn partial_sort_and_active_cursor_cleanup_on_cancel_and_explicit_disk_error() {
    for cancel_during_finish in [false, true] {
        let context = Context::current().unwrap();
        let workspace = Workspace::new(&context, Path::new("C:\\fixture")).unwrap();
        let path = workspace.path.clone();
        let mut sorter = Sorter::new(4096, false, workspace.clone());
        for order in 0..40 {
            sorter.push(row(order), &context).unwrap();
        }
        assert!(path.exists());
        if cancel_during_finish {
            context.cancelled.store(true, Ordering::Relaxed);
            assert!(sorter
                .finish(&context)
                .err()
                .unwrap()
                .message
                .contains("cancel"));
        } else {
            let mut cursor = sorter.finish(&context).unwrap();
            context.cancelled.store(true, Ordering::Relaxed);
            assert!(cursor
                .next(&context)
                .err()
                .unwrap()
                .message
                .contains("cancel"));
            drop(cursor);
        }
        drop(workspace);
        assert!(
            !path.exists(),
            "cancellation must delete only owned spill files/workspace"
        );
    }
    let context = Context::current().unwrap();
    let workspace = Workspace::new(&context, Path::new("C:\\fixture")).unwrap();
    let path = workspace.path.clone();
    workspace.prepare().unwrap();
    let (run, file) = Run::create(&context, 4096, &workspace).unwrap();
    drop(file);
    fs::remove_file(&run.path).unwrap();
    fs::create_dir(&run.path).unwrap();
    let mut run = run;
    let error = run.next(&context).err().unwrap();
    assert!(
        error.message.starts_with("filesystem listing spill:"),
        "{error}"
    );
    fs::remove_dir(&run.path).unwrap();
    drop((run, workspace));
    assert!(!path.exists());
}
