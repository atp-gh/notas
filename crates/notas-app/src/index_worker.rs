//! Dedicated SQLite index thread. The UI sends commands and receives events over async channels.

use std::path::PathBuf;
use std::thread;

use async_channel::{Receiver, Sender};
use notas_core::index::{Index, IndexSyncReport, SearchHit};

pub enum IndexCommand {
    SetVault {
        root: PathBuf,
        index_path: PathBuf,
    },
    SyncVault {
        force: bool,
    },
    Search {
        generation: u64,
        query: String,
        limit: usize,
    },
}

pub enum IndexEvent {
    Opened,
    Synced {
        report: IndexSyncReport,
    },
    SearchResults {
        generation: u64,
        query: String,
        hits: Vec<SearchHit>,
    },
    SearchFailed {
        generation: u64,
        query: String,
        message: String,
    },
    Error {
        message: String,
    },
}

/// Spawn the index worker thread.
pub fn spawn(
    commands: Receiver<IndexCommand>,
    events: Sender<IndexEvent>,
) -> Option<thread::JoinHandle<()>> {
    match thread::Builder::new()
        .name("notas-index".into())
        .spawn(move || run(commands, events))
    {
        Ok(handle) => Some(handle),
        Err(error) => {
            eprintln!("failed to spawn index worker: {error}");
            None
        }
    }
}

fn send(events: &Sender<IndexEvent>, event: IndexEvent) {
    let _ = events.try_send(event);
}

fn run(commands: Receiver<IndexCommand>, events: Sender<IndexEvent>) {
    let mut vault: Option<(PathBuf, Index)> = None;

    while let Ok(command) = commands.recv_blocking() {
        match command {
            IndexCommand::SetVault { root, index_path } => {
                vault = None;
                match Index::open(&index_path) {
                    Ok(mut index) => {
                        send(&events, IndexEvent::Opened);
                        match index.sync_with_vault(&root, false) {
                            Ok(report) => send(&events, IndexEvent::Synced { report }),
                            Err(error) => send(
                                &events,
                                IndexEvent::Error {
                                    message: error.to_string(),
                                },
                            ),
                        }
                        vault = Some((root, index));
                    }
                    Err(error) => send(
                        &events,
                        IndexEvent::Error {
                            message: format!("failed to open index: {error}"),
                        },
                    ),
                }
            }
            IndexCommand::SyncVault { force } => {
                if let Some((root, index)) = vault.as_mut() {
                    match index.sync_with_vault(root, force) {
                        Ok(report) => send(&events, IndexEvent::Synced { report }),
                        Err(error) => send(
                            &events,
                            IndexEvent::Error {
                                message: error.to_string(),
                            },
                        ),
                    }
                }
            }
            IndexCommand::Search {
                generation,
                query,
                limit,
            } => {
                let trimmed = query.trim().to_string();
                if trimmed.is_empty() {
                    send(
                        &events,
                        IndexEvent::SearchResults {
                            generation,
                            query: trimmed,
                            hits: Vec::new(),
                        },
                    );
                    continue;
                }
                let Some((_, index)) = vault.as_ref() else {
                    send(
                        &events,
                        IndexEvent::SearchResults {
                            generation,
                            query: trimmed,
                            hits: Vec::new(),
                        },
                    );
                    continue;
                };
                match index.search(&trimmed, limit) {
                    Ok(hits) => send(
                        &events,
                        IndexEvent::SearchResults {
                            generation,
                            query: trimmed,
                            hits,
                        },
                    ),
                    Err(error) => send(
                        &events,
                        IndexEvent::SearchFailed {
                            generation,
                            query: trimmed,
                            message: error.to_string(),
                        },
                    ),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_indexes_a_vault_and_answers_searches() {
        let temp = tempfile::tempdir().unwrap();
        let vault = temp.path().join("vault");
        let data = temp.path().join("data");
        std::fs::create_dir_all(&vault).unwrap();
        std::fs::write(
            vault.join("Alpha.md"),
            "# Alpha\n\nThe quick brown fox.\n本地优先的笔记软件支持同步。\n",
        )
        .unwrap();

        let (commands_tx, commands_rx) = async_channel::unbounded();
        let (events_tx, events_rx) = async_channel::unbounded();
        let worker = spawn(commands_rx, events_tx).expect("index worker");

        commands_tx
            .send_blocking(IndexCommand::SetVault {
                root: vault,
                index_path: data.join("index.sqlite"),
            })
            .unwrap();
        let mut synced = false;
        for _ in 0..4 {
            match events_rx.recv_blocking().unwrap() {
                IndexEvent::Opened => {}
                IndexEvent::Synced { report } => {
                    assert_eq!(report.added, 1);
                    synced = true;
                    break;
                }
                IndexEvent::Error { message } => panic!("index error: {message}"),
                _ => {}
            }
        }
        assert!(synced, "expected initial sync event");

        commands_tx
            .send_blocking(IndexCommand::Search {
                generation: 7,
                query: "quick".into(),
                limit: 10,
            })
            .unwrap();
        let hits = match events_rx.recv_blocking().unwrap() {
            IndexEvent::SearchResults {
                generation, hits, ..
            } => {
                assert_eq!(generation, 7);
                hits
            }
            other => panic!("unexpected event: {}", event_name(&other)),
        };
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "Alpha.md");

        commands_tx
            .send_blocking(IndexCommand::Search {
                generation: 8,
                query: "本地优先".into(),
                limit: 10,
            })
            .unwrap();
        let hits = match events_rx.recv_blocking().unwrap() {
            IndexEvent::SearchResults { hits, .. } => hits,
            other => panic!("unexpected event: {}", event_name(&other)),
        };
        assert_eq!(hits.len(), 1);

        drop(commands_tx);
        worker.join().unwrap();
    }

    fn event_name(event: &IndexEvent) -> &'static str {
        match event {
            IndexEvent::Opened => "opened",
            IndexEvent::Synced { .. } => "synced",
            IndexEvent::SearchResults { .. } => "search-results",
            IndexEvent::SearchFailed { .. } => "search-failed",
            IndexEvent::Error { .. } => "error",
        }
    }
}
