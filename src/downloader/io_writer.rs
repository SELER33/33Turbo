use super::storage::write_all_at;
use super::types::{SegmentState, SharedTask};
use crate::security::lock_or_recover;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

const QUEUE_CAPACITY: usize = 64;

enum WriteMsg {
    Write {
        offset: u64,
        data: Vec<u8>,
        seg_id: usize,
        gen: u64,
    },
    Barrier(oneshot::Sender<()>),
}

pub(super) struct DiskWriter {
    tx: Mutex<Option<mpsc::Sender<WriteMsg>>>,
    handle: AsyncMutex<Option<JoinHandle<()>>>,
}

impl DiskWriter {
    pub(super) fn spawn(file: Arc<File>, shared: Arc<Mutex<SharedTask>>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<WriteMsg>(QUEUE_CAPACITY);
        let handle = tokio::task::spawn_blocking(move || {
            while let Some(msg) = rx.blocking_recv() {
                match msg {
                    WriteMsg::Write {
                        offset,
                        data,
                        seg_id,
                        gen,
                    } => {
                        let len = data.len() as u64;
                        if let Err(e) = write_all_at(&file, &data, offset) {
                            let mut st = lock_or_recover(&shared);
                            if let Some(idx) = st.find_segment_index(seg_id, gen) {
                                st.segments[idx].in_flight =
                                    st.segments[idx].in_flight.saturating_sub(len);
                            }
                            st.fatal_error = Some(if matches!(e.raw_os_error(), Some(112 | 39)) {
                                "磁盘空间不足".into()
                            } else {
                                format!("写入磁盘失败: {}", e)
                            });
                            st.wake.notify_one();
                            break;
                        }
                        let mut st = lock_or_recover(&shared);
                        if let Some(idx) = st.find_segment_index(seg_id, gen) {
                            st.segments[idx].in_flight =
                                st.segments[idx].in_flight.saturating_sub(len);
                            let take = len.min(st.segment_undone(idx));
                            if st.segments[idx].done == 0 && take > 0 {
                                st.wake.notify_one();
                            }
                            st.segments[idx].done += take;
                            st.segments[idx].fail_count = 0;
                            st.downloaded += take;
                            if st.total_size.is_some() && st.segment_undone(idx) == 0 {
                                st.segments[idx].state = SegmentState::Finished;
                                st.wake.notify_one();
                            }
                        }
                    }
                    WriteMsg::Barrier(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
        });
        Arc::new(Self {
            tx: Mutex::new(Some(tx)),
            handle: AsyncMutex::new(Some(handle)),
        })
    }

    /// Reserve a queue slot first, then atomically compute offset and increment `in_flight`
    /// under `shared` lock so future cancellation can never leak `in_flight`.
    /// Returns `Ok(true)` if the segment is now finished or removed.
    pub(super) async fn enqueue_slice(
        &self,
        shared: &Arc<Mutex<SharedTask>>,
        mut data: Vec<u8>,
        seg_id: usize,
        gen: u64,
        is_locked: &mut bool,
    ) -> Result<bool, String> {
        if data.is_empty() {
            return Ok(false);
        }
        let tx = {
            let guard = lock_or_recover(&self.tx);
            guard
                .as_ref()
                .cloned()
                .ok_or_else(|| "disk writer closed".to_string())?
        };
        let permit = tx
            .reserve()
            .await
            .map_err(|_| "disk writer closed".to_string())?;
        let need_flush = {
            let mut st = lock_or_recover(shared);
            *is_locked = st.split_locked;
            st.consecutive_failures = 0;
            let idx = match st.find_segment_index(seg_id, gen) {
                Some(i) => i,
                None => return Ok(true),
            };
            let undone = st.segment_undone(idx);
            if undone == 0 {
                st.segments[idx].state = SegmentState::Finished;
                st.wake.notify_one();
                return Ok(true);
            }
            let in_flight = st.segments[idx].in_flight;
            let available = undone.saturating_sub(in_flight);
            if available == 0 {
                true
            } else {
                let take = (data.len() as u64).min(available) as usize;
                let offset = st.segments[idx].start + st.segments[idx].done + in_flight;
                let covers_rest = (take as u64) == available;
                st.segments[idx].in_flight = in_flight + take as u64;
                data.truncate(take);
                permit.send(WriteMsg::Write {
                    offset,
                    data,
                    seg_id,
                    gen,
                });
                covers_rest
            }
        };
        if need_flush {
            self.flush().await?;
            let mut st = lock_or_recover(shared);
            if let Some(idx) = st.find_segment_index(seg_id, gen) {
                if st.total_size.is_some() && st.segment_undone(idx) > 0 {
                    st.segments[idx].state = SegmentState::Error;
                    st.segments[idx].next_retry_at = Some(Instant::now());
                    st.wake.notify_one();
                }
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) async fn flush(&self) -> Result<(), String> {
        let tx = {
            let guard = lock_or_recover(&self.tx);
            match guard.as_ref() {
                Some(t) => t.clone(),
                None => return Ok(()),
            }
        };
        let (ack_tx, ack_rx) = oneshot::channel();
        tx.send(WriteMsg::Barrier(ack_tx))
            .await
            .map_err(|_| "disk writer closed".to_string())?;
        ack_rx.await.map_err(|_| "disk writer closed".to_string())
    }

    pub(super) async fn close_and_join(&self) {
        {
            let mut guard = lock_or_recover(&self.tx);
            guard.take();
        }
        let handle = self.handle.lock().await.take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}
