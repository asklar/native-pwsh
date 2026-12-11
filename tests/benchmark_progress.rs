// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

#[path = "../test-support/progress.rs"]
mod progress;
mod support;

use progress::ProgressLog;
use support::FreshWorkingDirectory;

#[test]
fn completed_progress_records_are_readable_before_writer_exit() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let path = fixture.path().join("progress.jsonl");
    let mut log = ProgressLog::create(&path).unwrap();
    let records = [
        serde_json::json!({"event": "runStarted", "cases": 2}),
        serde_json::json!({"event": "caseCompleted", "case": {"id": "snow-雪", "samples": 20}}),
        serde_json::json!({"event": "runCompleted", "failedCases": 0}),
    ];
    for (index, record) in records.iter().enumerate() {
        log.write(record).unwrap();
        let actual: Vec<serde_json::Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(actual, records[..=index]);
    }
}

#[test]
fn progress_output_never_overwrites_an_existing_file() {
    let fixture = FreshWorkingDirectory::new().unwrap();
    let path = fixture.path().join("existing.jsonl");
    std::fs::write(&path, b"preserve exactly").unwrap();
    assert_eq!(
        ProgressLog::create(&path).err().unwrap().kind(),
        std::io::ErrorKind::AlreadyExists
    );
    assert_eq!(std::fs::read(path).unwrap(), b"preserve exactly");
}
