/*
* Author: Jamius Siam
* Since: 07/12/2026
*/

//! The sessions' microphone and Keep Microphone On: a session's microphone keeps running for [`KEEP_ON`] after the
//! session drops its recording (that audio is discarded), and the next session on the same device and rate takes it
//! over, so it starts without opening the device again. Turning the setting off or picking another microphone releases
//! a waiting one at its next chunk; a new session with either releases it at once.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use iris_core::dictation::controller::{AudioChunk, Recording};
use iris_core::settings::Settings;
use iris_core::stt::SttError;
use tokio::sync::mpsc::{self, UnboundedSender};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{Instant, timeout_at};

/// How long a finished session's microphone stays on.
pub const KEEP_ON: Duration = Duration::from_secs(30);

/// Opens `device` ("" = the system default) at `rate` Hz.
type Open = Box<dyn Fn(&str, u32) -> Recording + Send + Sync>;

type Sender = UnboundedSender<Result<AudioChunk, SttError>>;

#[derive(Clone)]
pub struct Microphone {
    inner: Arc<Inner>,
}

struct Inner {
    open: Open,
    settings: Arc<watch::Sender<Settings>>,
    kept: Mutex<Option<Kept>>,
}

/// A microphone kept on: its device, rate and the pump that feeds the session that has it.
struct Kept {
    device: String,
    rate: u32,
    slot: Arc<Mutex<Slot>>,
    pump: JoinHandle<()>,
}

/// The session a kept microphone feeds. A session takes it only while the pump runs: both sides decide under its
/// lock, so a session never waits on a microphone that just ended.
#[derive(Default)]
struct Slot {
    to: Option<Sender>,
    ended: bool,
}

impl Microphone {
    pub fn new(settings: Arc<watch::Sender<Settings>>, open: Open) -> Self {
        Self { inner: Arc::new(Inner { open, settings, kept: Mutex::new(None) }) }
    }

    /// A session's recording from the selected microphone at `rate` Hz; the kept one if it matches. Needs the tokio
    /// runtime (the pump is a task).
    pub fn record(&self, rate: u32) -> Recording {
        let (device, keep_on) = {
            let s = self.inner.settings.borrow();
            (s.microphone_device.clone(), s.keep_microphone_on)
        };
        let mut kept = lock(&self.inner.kept);
        let (tx, rx) = mpsc::unbounded_channel();
        if keep_on
            && let Some(k) = kept.as_ref()
            && k.device == device
            && k.rate == rate
        {
            let mut slot = lock(&k.slot);
            if !slot.ended {
                slot.to = Some(tx);
                return rx;
            }
        }
        if let Some(k) = kept.take() {
            // Dropping its recording releases the microphone.
            k.pump.abort();
        }
        if !keep_on {
            return (self.inner.open)(&device, rate);
        }
        let slot = Arc::new(Mutex::new(Slot { to: Some(tx), ended: false }));
        let mic = (self.inner.open)(&device, rate);
        let pump = tokio::spawn(pump(mic, slot.clone(), self.inner.settings.clone(), device.clone()));
        *kept = Some(Kept { device, rate, slot, pump });
        rx
    }
}

/// Feeds the session in `slot` from `mic`; once that session drops its recording, discards the audio and ends (which
/// releases the microphone) after [`KEEP_ON`] or when the setting or device changes. A microphone error ends it too,
/// after reaching the session that has it: a failed microphone sends nothing more.
async fn pump(mut mic: Recording, slot: Arc<Mutex<Slot>>, settings: Arc<watch::Sender<Settings>>, device: String) {
    // When to release it, once no session has it.
    let mut release_at: Option<Instant> = None;
    // Ends holding the lock it decided under, so no session takes it in between.
    let mut ended = loop {
        let next = match release_at {
            Some(at) => timeout_at(at, mic.recv()).await.ok(),
            None => Some(mic.recv().await),
        };
        let mut slot = lock(&slot);
        let chunk = match next {
            Some(Some(chunk)) => chunk,
            // Expired, unless a session took it meanwhile.
            None if slot.to.is_some() => {
                release_at = None;
                continue;
            }
            None | Some(None) => break slot,
        };
        let failed = chunk.is_err();
        let sent = slot.to.as_ref().is_some_and(|to| to.send(chunk).is_ok());
        if failed {
            break slot;
        }
        if sent {
            release_at = None;
            continue;
        }
        slot.to = None;
        let s = settings.borrow();
        let expired = release_at.is_some_and(|at| Instant::now() >= at);
        if !s.keep_microphone_on || s.microphone_device != device || expired {
            break slot;
        }
        if release_at.is_none() {
            release_at = Some(Instant::now() + KEEP_ON);
            log::debug!("Keeping the microphone on for {} s", KEEP_ON.as_secs());
        }
    };
    ended.ended = true;
    // A session that has it sees its recording end (e.g. after the error).
    ended.to = None;
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use iris_core::settings::{Values, to_settings};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tokio::time::sleep;

    /// Each open sends a chunk every 50 ms until its recording is dropped; with `fail` set, an error and then nothing
    /// (as a failed recorder).
    struct Fake {
        opens: Arc<AtomicUsize>,
        open: Arc<AtomicUsize>,
        fail: Arc<AtomicBool>,
    }

    fn setup(keep_on: bool) -> (Microphone, Arc<watch::Sender<Settings>>, Fake) {
        let defaults = to_settings(&Values::new(), &Default::default()).unwrap();
        let settings = Arc::new(watch::channel(Settings { keep_microphone_on: keep_on, ..defaults }).0);
        let fake = Fake { opens: Arc::default(), open: Arc::default(), fail: Arc::default() };
        let (opens, open, fail) = (fake.opens.clone(), fake.open.clone(), fake.fail.clone());
        let microphone = Microphone::new(
            settings.clone(),
            Box::new(move |_, _| {
                opens.fetch_add(1, Ordering::SeqCst);
                open.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = mpsc::unbounded_channel();
                let (open, fail) = (open.clone(), fail.clone());
                tokio::spawn(async move {
                    while tx.send(Ok(AudioChunk { bytes: vec![0; 2], levels: vec![], read_at: Instant::now() })).is_ok()
                    {
                        if fail.load(Ordering::SeqCst) {
                            let _ = tx.send(Err(SttError("Couldn't open the microphone".into())));
                            tx.closed().await;
                            break;
                        }
                        tokio::select! {
                            _ = tx.closed() => break,
                            _ = sleep(Duration::from_millis(50)) => {}
                        }
                    }
                    open.fetch_sub(1, Ordering::SeqCst);
                });
                rx
            }),
        );
        (microphone, settings, fake)
    }

    impl Fake {
        fn opens(&self) -> usize {
            self.opens.load(Ordering::SeqCst)
        }

        fn is_open(&self) -> bool {
            self.open.load(Ordering::SeqCst) > 0
        }
    }

    async fn run_for(ms: u64) {
        sleep(Duration::from_millis(ms)).await;
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn off_releases_the_microphone_with_the_session() {
        let (microphone, _, fake) = setup(false);
        let mut recording = microphone.record(16_000);
        assert!(recording.recv().await.is_some());
        drop(recording);
        run_for(100).await;
        assert!(!fake.is_open());
    }

    #[tokio::test(start_paused = true)]
    async fn on_keeps_the_microphone_for_the_next_session_within_30_s() {
        let (microphone, _, fake) = setup(true);
        let mut first = microphone.record(16_000);
        assert!(first.recv().await.is_some());
        drop(first);
        run_for(29_000).await;
        assert!(fake.is_open());

        let mut second = microphone.record(16_000);
        assert!(second.recv().await.is_some());
        assert_eq!(1, fake.opens());
        drop(second);
        run_for(29_000).await;
        assert!(fake.is_open());
        run_for(2_000).await;
        assert!(!fake.is_open());

        let mut third = microphone.record(16_000);
        assert!(third.recv().await.is_some());
        assert_eq!(2, fake.opens());
    }

    #[tokio::test(start_paused = true)]
    async fn turning_it_off_or_another_rate_releases_the_kept_microphone() {
        let (microphone, settings, fake) = setup(true);
        drop(microphone.record(16_000));
        run_for(100).await;
        settings.send_modify(|s| s.keep_microphone_on = false);
        run_for(100).await;
        assert!(!fake.is_open());

        settings.send_modify(|s| s.keep_microphone_on = true);
        drop(microphone.record(16_000));
        run_for(100).await;
        let mut other = microphone.record(24_000);
        assert!(other.recv().await.is_some());
        assert_eq!(3, fake.opens());
        run_for(100).await;
        // Only the new one.
        assert_eq!(1, fake.open.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn a_microphone_error_ends_the_session_and_the_next_one_opens_it_again() {
        let (microphone, _, fake) = setup(true);
        let mut first = microphone.record(16_000);
        assert!(first.recv().await.unwrap().is_ok());
        fake.fail.store(true, Ordering::SeqCst);
        run_for(60).await;
        while let Some(chunk) = first.recv().await {
            if chunk.is_err() {
                break;
            }
        }
        assert!(first.recv().await.is_none());
        run_for(10).await;
        assert!(!fake.is_open());

        fake.fail.store(false, Ordering::SeqCst);
        let mut second = microphone.record(16_000);
        assert!(second.recv().await.unwrap().is_ok());
        assert_eq!(2, fake.opens());
    }
}
