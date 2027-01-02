use super::storage::write_all_at;
use super::types::{SegmentState, SharedTask};
use crate::security::lock_or_recover;
use axum::body::Bytes;
use std::fs::File;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio::task::JoinHandle;

const QUEUE_CAPACITY: usize = 64;

// Start flushing earlier dirty pages while the network is still active. Use
// a separate handle to the same file object, never a second pathname lookup.
// The foreground sync_data at publication remains mandatory.
#[cfg(windows)]
fn early_flush(file: &File) -> Option<std::thread::JoinHandle<std::io::Result<()>>> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    #[link(name = "kernel32")]
    extern "system" {
        fn ReOpenFile(file: RawHandle, access: u32, share: u32, flags: u32) -> RawHandle;
    }
    const GENERIC_WRITE: u32 = 0x4000_0000;
    const SHARE_READ_WRITE_DELETE: u32 = 7;
    // SAFETY: file owns a live Windows file handle for the duration of the call.
    let handle = unsafe {
        ReOpenFile(
            file.as_raw_handle(),
            GENERIC_WRITE,
            SHARE_READ_WRITE_DELETE,
            0,
        )
    };
    if handle as isize == -1 || handle.is_null() {
        return None;
    }
    // SAFETY: the new handle is uniquely owned and closed by File on drop.
    let handle = unsafe { File::from_raw_handle(handle) };
    std::thread::Builder::new()
        .name("turbo-flush".into())
        .spawn(move || handle.sync_data())
        .ok()
}

enum WriteMsg {
    Write {
        offset: u64,
        data: Bytes,
        seg_id: usize,
        gen: u64,
    },
    Barrier(oneshot::Sender<()>),
}

pub(super) struct DiskWriter {
    #[cfg(debug_assertions)]
    pub last_queued: Mutex<Option<Instant>>,
    tx: Mutex<Option<mpsc::Sender<WriteMsg>>>,
    handle: AsyncMutex<Option<JoinHandle<()>>>,
}

impl DiskWriter {
    pub(super) fn spawn(file: Arc<File>, shared: Arc<Mutex<SharedTask>>) -> Arc<Self> {
        let (tx, mut rx) = mpsc::channel::<WriteMsg>(QUEUE_CAPACITY);
        let handle = tokio::task::spawn_blocking(move || {
            #[cfg(windows)]
            let mut flush_at = file
                .metadata()
                .ok()
                .map(|m| m.len())
                .filter(|&n| n >= 128 << 20)
                .map(|n| n - (n / 2).min(512 << 20));
            #[cfg(windows)]
            let mut flushing = None;
            // Once the writer is awake, consume outstanding entries without
            // parking the blocking thread again for every network buffer.
            while let Some(msg) = rx.try_recv().ok().or_else(|| rx.blocking_recv()) {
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
                            #[cfg(windows)]
                            if flush_at
                                .is_some_and(|n| st.downloaded >= n && st.downloaded - take < n)
                            {
                                flush_at = None;
                                drop(st);
                                flushing = early_flush(&file);
                            }
                        }
                    }
                    WriteMsg::Barrier(ack) => {
                        let _ = ack.send(());
                    }
                }
            }
            #[cfg(windows)]
            if let Some(job) = flushing {
                if let Err(e) = job
                    .join()
                    .unwrap_or_else(|_| Err(std::io::Error::other("flush worker stopped")))
                {
                    let mut st = lock_or_recover(&shared);
                    st.fatal_error
                        .get_or_insert_with(|| format!("保存文件失败，请检查磁盘空间后重试: {e}"));
                    st.wake.notify_one();
                }
            }
        });
        Arc::new(Self {
            #[cfg(debug_assertions)]
            last_queued: Mutex::new(None),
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
        mut data: Bytes,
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
                #[cfg(debug_assertions)]
                if covers_rest {
                    *lock_or_recover(&self.last_queued) = Some(Instant::now());
                }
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
