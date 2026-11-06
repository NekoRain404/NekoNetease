//! Decoding ahead of the real-time audio callback into a bounded PCM queue.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, sync_channel};
use std::thread;
use std::time::Duration;

use nekonetease_core::error::AppError;

use super::audio::{AudioSource, ChannelCount, Sample, SampleRate, SeekError, SourceFormat};

const PCM_BLOCK_SAMPLES: usize = 16 * 1024;
const PCM_QUEUE_BLOCKS: usize = 24;
const SOURCE_POLL_INTERVAL: Duration = Duration::from_millis(2);

const BUFFERING: u8 = 0;
const PLAYING: u8 = 1;
const ENDED: u8 = 2;

/// State reported by the buffered decoder source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BufferState {
    /// The worker has not supplied another PCM block yet.
    Buffering,
    /// PCM is available to the audio callback.
    Playing,
    /// The decoder reached the end of its source.
    Ended,
}

struct Shared {
    cancelled: AtomicBool,
    state: AtomicU8,
}

#[derive(Clone, Copy)]
struct Metadata {
    channels: ChannelCount,
    sample_rate: SampleRate,
    format: SourceFormat,
    total_duration: Option<Duration>,
}

/// A decoded source whose producer runs on a worker thread and whose consumer never waits.
///
/// Open this on a blocking worker: it waits for the decoder to open and produce its first bounded
/// PCM block, so the caller can build the output converter with a known shape. Subsequent network
/// reads and codec work happen on the detached producer thread. Dropping the source disconnects
/// the bounded channel and asks that thread to stop.
pub struct BufferedAudioSource {
    receiver: Receiver<Vec<Sample>>,
    current: std::vec::IntoIter<Sample>,
    shared: Arc<Shared>,
    metadata: Metadata,
}

impl BufferedAudioSource {
    /// Opens a blocking decoder on its own thread and returns after its first PCM block is ready.
    pub fn open<F, S>(factory: F) -> Result<Self, AppError>
    where
        F: FnOnce() -> Result<S, AppError> + Send + 'static,
        S: AudioSource + 'static,
    {
        let (sender, receiver) = sync_channel(PCM_QUEUE_BLOCKS);
        let (ready_sender, ready_receiver) = sync_channel(1);
        let shared =
            Arc::new(Shared { cancelled: AtomicBool::new(false), state: AtomicU8::new(BUFFERING) });
        let worker_shared = Arc::clone(&shared);
        thread::Builder::new()
            .name("neko-decoder".to_owned())
            .spawn(move || {
                let mut source = match factory() {
                    Ok(source) => source,
                    Err(error) => {
                        worker_shared.state.store(ENDED, Ordering::Release);
                        let _ = ready_sender.send(Err(error));
                        return;
                    }
                };
                let metadata = Metadata {
                    channels: source.channels(),
                    sample_rate: source.sample_rate(),
                    format: source.format(),
                    total_duration: source.total_duration(),
                };
                let first = read_block(&mut source, &worker_shared.cancelled);
                if first.is_empty() {
                    let _ = ready_sender.send(Err(AppError::Player(
                        "Decoder produced no audio samples".to_owned(),
                    )));
                    return;
                }
                if sender.send(first).is_err() {
                    return;
                }
                if ready_sender.send(Ok(metadata)).is_err() {
                    return;
                }

                while !worker_shared.cancelled.load(Ordering::Acquire) {
                    let block = read_block(&mut source, &worker_shared.cancelled);
                    if block.is_empty() || sender.send(block).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| AppError::io("Unable to start the audio decoder worker", error))?;

        let metadata = ready_receiver.recv().map_err(|_| {
            AppError::Player("Audio decoder worker stopped before opening the source".to_owned())
        })??;
        Ok(Self { receiver, current: Vec::new().into_iter(), shared, metadata })
    }

    /// Current buffering state, suitable for transport status and UI publication.
    #[must_use]
    pub fn state(&self) -> BufferState {
        match self.shared.state.load(Ordering::Acquire) {
            PLAYING => BufferState::Playing,
            ENDED => BufferState::Ended,
            _ => BufferState::Buffering,
        }
    }
}

impl Iterator for BufferedAudioSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(sample) = self.current.next() {
            return Some(sample);
        }

        match self.receiver.try_recv() {
            Ok(block) => {
                self.current = block.into_iter();
                self.shared.state.store(PLAYING, Ordering::Release);
                self.current.next()
            }
            Err(TryRecvError::Empty) => {
                self.shared.state.store(BUFFERING, Ordering::Release);
                None
            }
            // Disconnection is observed only after all queued blocks are consumed.
            // A separate completion flag can race an earlier empty-queue observation.
            Err(TryRecvError::Disconnected) => {
                self.shared.state.store(ENDED, Ordering::Release);
                None
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (0, None)
    }
}

impl AudioSource for BufferedAudioSource {
    fn channels(&self) -> ChannelCount {
        self.metadata.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.metadata.sample_rate
    }

    fn format(&self) -> SourceFormat {
        self.metadata.format
    }

    fn dsp_engaged(&self) -> bool {
        false
    }

    fn total_duration(&self) -> Option<Duration> {
        self.metadata.total_duration
    }

    fn is_buffering(&self) -> bool {
        self.state() == BufferState::Buffering
    }

    fn try_seek(&mut self, _pos: Duration) -> Result<(), SeekError> {
        Err(SeekError::NotSupported { underlying_source: "buffered decoder" })
    }
}

impl Drop for BufferedAudioSource {
    fn drop(&mut self) {
        self.shared.cancelled.store(true, Ordering::Release);
    }
}

fn read_block<S: AudioSource>(source: &mut S, cancelled: &AtomicBool) -> Vec<Sample> {
    let mut block = Vec::with_capacity(PCM_BLOCK_SAMPLES);
    while block.len() < PCM_BLOCK_SAMPLES && !cancelled.load(Ordering::Acquire) {
        if let Some(sample) = source.next() {
            block.push(sample);
        } else if source.is_buffering() {
            thread::sleep(SOURCE_POLL_INTERVAL);
        } else {
            break;
        }
    }
    block
}

#[cfg(test)]
#[path = "tests/buffered_tests.rs"]
mod tests;
