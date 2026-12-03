// SPDX-License-Identifier: Apache-2.0
//! Deterministic synthetic bridge for the developer demo.
//!
//! `send` only enqueues fixture events; it never spawns a network task or reads
//! credentials. The event vocabulary is the production one, so the shell can
//! exercise the same state machine without special-casing the demo.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_channel::{Receiver, Sender};

use crate::bridge::{
    BatchReceipt, BatchRequest, BridgeCapabilities, BridgeCommand, BridgeError, BridgeEvent,
    ConnectionMode, ItemId, ItemPhase, ItemStatus, ListRequest, MessageLevel, SettingsCheck,
    TransferBridge,
};
use crate::estimate::format_bytes;
use crate::settings::AppSettings;

use super::data::{DemoCatalog, DemoLocale};
use super::DemoWorld;

/// Localised status text for synthetic events. The fixture labels come from the
/// catalog; these short strings live in the demo module because they describe
/// synthetic events that production i18n must not claim.
fn demo_message(locale: DemoLocale, en: &str, zh: &str) -> String {
    match locale {
        DemoLocale::En => en.to_owned(),
        DemoLocale::Zh => zh.to_owned(),
    }
}

pub struct DemoBridge {
    events: Receiver<BridgeEvent>,
    sender: Sender<BridgeEvent>,
    recent: Arc<Mutex<Vec<BridgeEvent>>>,
    revision: AtomicU64,
    closed: AtomicBool,
    store: Arc<super::DemoStore>,
    catalog: DemoCatalog,
    locale: DemoLocale,
}

impl DemoBridge {
    pub fn new(world: &DemoWorld) -> Self {
        let (sender, events) = async_channel::unbounded();
        let bridge = Self {
            events,
            sender,
            recent: Arc::new(Mutex::new(Vec::new())),
            revision: AtomicU64::new(0),
            closed: AtomicBool::new(false),
            store: world.store.clone(),
            catalog: world.catalog.clone(),
            locale: world.request.locale,
        };
        // The shell renders the header/footer from bridge events. A populated
        // fixture establishes a synthetic connected state before the first
        // frame instead of leaving a misleading "Not connected" label over demo
        // data. The zero-connection scenario must stay Not connected just like
        // a production first launch.
        if !bridge.catalog.accounts.is_empty() {
            bridge.emit(BridgeEvent::ConnectionChanged {
                mode: ConnectionMode::Connected,
                detail: demo_message(
                    bridge.locale,
                    "Demo fixture connected in memory; no cloud request was made.",
                    "演示数据已在内存中连接；未发出任何云端请求。",
                ),
            });
        }
        bridge
    }

    fn emit(&self, event: BridgeEvent) {
        if let Ok(mut recent) = self.recent.lock() {
            recent.push(event.clone());
            if recent.len() > crate::bridge::RECENT_EVENT_CAPACITY {
                recent.remove(0);
            }
        }
        let _ = self.sender.try_send(event);
    }

    fn emit_message(&self, level: MessageLevel, text: impl Into<String>) {
        self.emit(BridgeEvent::Message {
            level,
            text: text.into(),
        });
    }

    fn begin_connect(&self) {
        if self.catalog.accounts.is_empty() {
            // The zero-connection fixture has no saved account to connect as.
            self.emit(BridgeEvent::ConnectionChanged {
                mode: ConnectionMode::NotConnected,
                detail: demo_message(
                    self.locale,
                    "No demo connection is saved; the zero-connection state stays empty.",
                    "演示中没有已保存的连接；零连接状态保持不变。",
                ),
            });
            return;
        }
        self.emit(BridgeEvent::ConnectionChanged {
            mode: ConnectionMode::Connected,
            detail: demo_message(
                self.locale,
                "Demo connection is synthetic; no cloud request was made.",
                "演示连接为合成数据；未发出任何云端请求。",
            ),
        });
    }

    fn begin_upload(&self, request: BatchRequest) {
        let files = request.files;
        let total = files.len();
        self.emit(BridgeEvent::BatchAccepted(BatchReceipt {
            batch_id: "demo-batch-001".to_owned(),
            accepted_items: total,
            rejected: Vec::new(),
        }));
        self.emit(BridgeEvent::BatchStarted { total });
        for (index, file) in files.iter().enumerate() {
            let id = ItemId::new(file.key.clone());
            let phase = match index {
                0 => ItemPhase::Uploading,
                1 => ItemPhase::Verifying,
                2 => ItemPhase::Pending,
                _ => ItemPhase::Verified,
            };
            let bytes_done = match phase {
                ItemPhase::Uploading => file.size_bytes * 3 / 5,
                ItemPhase::Verifying => file.size_bytes,
                ItemPhase::Pending => 0,
                _ => file.size_bytes,
            };
            self.emit(BridgeEvent::ItemStatus(ItemStatus {
                id,
                phase,
                bytes_done,
                bytes_total: file.size_bytes,
                attempts: 1,
                message: match phase {
                    ItemPhase::Uploading => demo_message(
                        self.locale,
                        "Synthetic upload in progress · no network",
                        "合成上传进行中 · 无网络",
                    ),
                    ItemPhase::Verifying => demo_message(
                        self.locale,
                        "Synthetic CRC64 verification",
                        "合成 CRC64 校验",
                    ),
                    ItemPhase::Pending => demo_message(
                        self.locale,
                        "Queued behind the demo queue",
                        "演示队列中等待",
                    ),
                    _ => demo_message(self.locale, "Synthetic upload verified", "合成上传已校验"),
                },
                archive: None,
            }));
        }
        self.emit(BridgeEvent::BatchFinished {
            succeeded: total,
            failed: 0,
            skipped: 0,
            uncertain: 0,
        });
        self.emit_message(
            MessageLevel::Info,
            demo_message(
                self.locale,
                &format!(
                    "Demo: {} file(s), {}, simulated with no OSS request.",
                    total,
                    format_bytes(files.iter().map(|file| file.size_bytes).sum())
                ),
                &format!(
                    "演示：{} 个文件，总计 {}，全部为模拟，未发出 OSS 请求。",
                    total,
                    format_bytes(files.iter().map(|file| file.size_bytes).sum())
                ),
            ),
        );
    }

    fn begin_list(&self, request: ListRequest) {
        self.emit(BridgeEvent::ListingStarted);
        let bucket = request.settings.bucket.clone();
        let account = self
            .catalog
            .accounts
            .iter()
            .find(|account| account.bucket(&bucket).is_some())
            .map(|account| account.id.clone())
            .unwrap_or_else(|| super::PERSONAL_ACCOUNT.to_owned());
        let continuation = request.continuation_token.as_deref();
        match self.store.list_dir(
            &account,
            &bucket,
            &request.settings.prefix,
            Some("/"),
            continuation,
        ) {
            Ok(page) => self.emit(BridgeEvent::ListingLoaded {
                objects: page
                    .objects
                    .into_iter()
                    .map(|object| crate::bridge::RemoteObject {
                        key: object.key.as_str().to_owned(),
                        size_bytes: object.size,
                        class: object.storage_class.as_str().to_owned(),
                        last_modified: object.last_modified,
                    })
                    .collect(),
                truncated: page.next.is_some(),
                next_continuation_token: page.next,
                append: continuation.is_some(),
            }),
            Err(error) => {
                self.emit_message(MessageLevel::Error, error.to_string());
                self.emit(BridgeEvent::ListingLoaded {
                    objects: Vec::new(),
                    truncated: false,
                    next_continuation_token: None,
                    append: continuation.is_some(),
                });
            }
        }
    }

    fn status_for_key(&self, key: &str, phase: ItemPhase, message: &str) -> ItemStatus {
        let object = self.catalog.buckets().find_map(|bucket| {
            bucket
                .objects()
                .into_iter()
                .find(|object| object.key == key)
        });
        let bytes_total = object
            .as_ref()
            .map(|object| object.size_bytes)
            .unwrap_or(50_000_000);
        let bytes_done = match phase {
            ItemPhase::Pending | ItemPhase::Paused | ItemPhase::RetryPending => 0,
            ItemPhase::Skipped | ItemPhase::Conflict => bytes_total,
            _ => bytes_total,
        };
        ItemStatus {
            id: ItemId::new(key),
            phase,
            bytes_done,
            bytes_total,
            attempts: 1,
            message: message.to_owned(),
            archive: object.map(|object| {
                crate::estimate::archive_decision(
                    object.size_bytes,
                    phase == ItemPhase::Verified || phase == ItemPhase::Archived,
                    true,
                    false,
                )
            }),
        }
    }

    fn archive_items(&self, ids: &[ItemId]) {
        for id in ids {
            self.emit(BridgeEvent::ItemStatus(self.status_for_key(
                id.as_str(),
                ItemPhase::ArchivePending,
                &demo_message(
                    self.locale,
                    "Synthetic archive copy queued",
                    "合成归档复制已排队",
                ),
            )));
            self.emit(BridgeEvent::ItemStatus(self.status_for_key(
                id.as_str(),
                ItemPhase::Archived,
                &demo_message(
                    self.locale,
                    "Synthetic archive copy complete",
                    "合成归档复制完成",
                ),
            )));
        }
    }

    fn handle(&self, command: BridgeCommand) -> Result<(), BridgeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(BridgeError::Other(
                "The demo bridge is shutting down.".to_owned(),
            ));
        }
        match command {
            BridgeCommand::Shutdown => {
                self.closed.store(true, Ordering::SeqCst);
            }
            BridgeCommand::Connect { .. } => {
                self.begin_connect();
            }
            BridgeCommand::Disconnect => {
                self.emit(BridgeEvent::ConnectionChanged {
                    mode: ConnectionMode::NotConnected,
                    detail: demo_message(
                        self.locale,
                        "Demo disconnected; no cloud session existed.",
                        "演示已断开；本就没有云端会话。",
                    ),
                });
            }
            BridgeCommand::Pause => {
                self.emit(BridgeEvent::ConnectionChanged {
                    mode: ConnectionMode::Paused,
                    detail: demo_message(
                        self.locale,
                        "Demo paused at the visible queue boundary.",
                        "演示已在可见队列边界暂停。",
                    ),
                });
            }
            BridgeCommand::Resume => {
                self.emit(BridgeEvent::ConnectionChanged {
                    mode: if self.catalog.accounts.is_empty() {
                        ConnectionMode::NotConnected
                    } else {
                        ConnectionMode::Connected
                    },
                    detail: if self.catalog.accounts.is_empty() {
                        demo_message(
                            self.locale,
                            "No demo connection exists; nothing was resumed.",
                            "演示中没有连接；没有可继续的会话。",
                        )
                    } else {
                        demo_message(self.locale, "Demo resumed.", "演示已继续。")
                    },
                });
            }
            BridgeCommand::UploadStart(request) => self.begin_upload(*request),
            BridgeCommand::ListRefresh(request) => self.begin_list(request),
            BridgeCommand::Retry { item, .. } => {
                self.emit(BridgeEvent::ItemStatus(self.status_for_key(
                    item.as_str(),
                    ItemPhase::RetryPending,
                    &demo_message(
                        self.locale,
                        "Demo retry queued; no real request will be sent.",
                        "演示重试已排队；不会发出真实请求。",
                    ),
                )));
            }
            BridgeCommand::RetryAllFailed { .. } => {
                self.emit_message(
                    MessageLevel::Info,
                    demo_message(
                        self.locale,
                        "Demo retry-all is a no-op for synthetic items.",
                        "演示中重试全部对合成条目为空操作。",
                    ),
                );
            }
            BridgeCommand::SkipConflict(item) => {
                self.emit(BridgeEvent::ItemStatus(self.status_for_key(
                    item.as_str(),
                    ItemPhase::Skipped,
                    &demo_message(
                        self.locale,
                        "Synthetic conflict skipped; nothing was overwritten.",
                        "已跳过合成冲突；没有覆盖任何对象。",
                    ),
                )));
            }
            BridgeCommand::ArchiveBatch { items, .. } => self.archive_items(&items),
            BridgeCommand::ArchiveItem { item, .. } => self.archive_items(&[item]),
            BridgeCommand::Reconcile { item, .. } => {
                self.emit(BridgeEvent::ItemStatus(self.status_for_key(
                    item.as_str(),
                    ItemPhase::Verified,
                    &demo_message(
                        self.locale,
                        "Synthetic HEAD reconciliation returned the fixture state.",
                        "合成 HEAD 对账返回固定状态。",
                    ),
                )));
            }
            BridgeCommand::LoadDurable { .. } => {
                self.emit(BridgeEvent::HistoryLoaded(Vec::new()));
                self.emit_message(
                    MessageLevel::Info,
                    demo_message(
                        self.locale,
                        "Demo has no durable manifest; nothing was loaded.",
                        "演示没有持久清单；未加载任何记录。",
                    ),
                );
            }
        }
        Ok(())
    }
}

impl TransferBridge for DemoBridge {
    fn capabilities(&self) -> BridgeCapabilities {
        BridgeCapabilities {
            remote_transfer: true,
            remote_listing: true,
            remote_archive: true,
            verification: true,
        }
    }

    fn send(&self, command: BridgeCommand) -> Result<(), BridgeError> {
        self.handle(command)
    }

    fn revoke_scope(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn check_settings(&self, settings: &AppSettings) -> SettingsCheck {
        match settings.validate_for_remote() {
            Ok(()) => SettingsCheck {
                accepted: true,
                detail: demo_message(
                    self.locale,
                    "Demo settings are locally valid; no cloud check was made.",
                    "演示设置本地合法；未做云端检查。",
                ),
            },
            Err(issues) => SettingsCheck {
                accepted: false,
                detail: issues
                    .iter()
                    .map(|issue| issue.message.clone())
                    .collect::<Vec<_>>()
                    .join(" "),
            },
        }
    }

    fn events(&self) -> Receiver<BridgeEvent> {
        self.events.clone()
    }

    fn recent_events(&self) -> Vec<BridgeEvent> {
        self.recent
            .lock()
            .map(|events| events.clone())
            .unwrap_or_default()
    }

    fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    fn backend_label(&self) -> &'static str {
        "Demo fixture · synthetic, no network"
    }
}
