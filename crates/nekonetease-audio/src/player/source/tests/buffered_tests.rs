use super::*;
use std::num::NonZero;
use std::sync::{Condvar, Mutex};

fn queued_source() -> (std::sync::mpsc::SyncSender<Vec<Sample>>, BufferedAudioSource) {
    let (sender, receiver) = sync_channel(PCM_QUEUE_BLOCKS);
    let source = BufferedAudioSource {
        receiver,
        current: Vec::new().into_iter(),
        shared: Arc::new(Shared {
            cancelled: AtomicBool::new(false),
            state: AtomicU8::new(BUFFERING),
        }),
        metadata: Metadata {
            channels: NonZero::<u16>::MIN,
            sample_rate: NonZero::new(44_100).unwrap_or(NonZero::<u32>::MIN),
            format: SourceFormat::F32,
            total_duration: None,
        },
    };
    (sender, source)
}

#[test]
fn queued_tail_blocks_are_played_before_end_of_stream() -> Result<(), Box<dyn std::error::Error>> {
    let (sender, mut source) = queued_source();
    sender.send(vec![0.25; PCM_BLOCK_SAMPLES])?;
    sender.send(vec![0.5, 0.75])?;
    drop(sender);

    let samples: Vec<_> = source.by_ref().collect();

    assert_eq!(samples.len(), PCM_BLOCK_SAMPLES + 2);
    assert_eq!(&samples[PCM_BLOCK_SAMPLES..], &[0.5, 0.75]);
    assert_eq!(source.state(), BufferState::Ended);
    Ok(())
}

#[test]
fn an_empty_queue_recovers_when_the_final_block_arrives() -> Result<(), Box<dyn std::error::Error>>
{
    let (sender, mut source) = queued_source();
    assert_eq!(source.next(), None);
    assert_eq!(source.state(), BufferState::Buffering);

    sender.send(vec![0.5, 0.75])?;
    drop(sender);

    assert_eq!(source.next(), Some(0.5));
    assert_eq!(source.state(), BufferState::Playing);
    assert_eq!(source.next(), Some(0.75));
    assert_eq!(source.state(), BufferState::Playing);
    assert_eq!(source.next(), None);
    assert_eq!(source.state(), BufferState::Ended);
    Ok(())
}

struct GatedSource {
    position: usize,
    release: Arc<(Mutex<bool>, Condvar)>,
    finished: std::sync::mpsc::Sender<()>,
}

impl Drop for GatedSource {
    fn drop(&mut self) {
        let _ = self.finished.send(());
    }
}

impl Iterator for GatedSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.position == PCM_BLOCK_SAMPLES {
            let (released, wake) = &*self.release;
            let mut released = released.lock().ok()?;
            while !*released {
                released = wake.wait(released).ok()?;
            }
        }
        if self.position > PCM_BLOCK_SAMPLES {
            return None;
        }
        let sample = if self.position == PCM_BLOCK_SAMPLES { 0.75 } else { 0.25 };
        self.position += 1;
        Some(sample)
    }
}

impl AudioSource for GatedSource {
    fn channels(&self) -> ChannelCount {
        NonZero::<u16>::MIN
    }

    fn sample_rate(&self) -> SampleRate {
        NonZero::new(44_100).unwrap_or(NonZero::<u32>::MIN)
    }

    fn format(&self) -> SourceFormat {
        SourceFormat::F32
    }

    fn dsp_engaged(&self) -> bool {
        false
    }

    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::from_secs(1))
    }

    fn try_seek(&mut self, _pos: Duration) -> Result<(), SeekError> {
        Err(SeekError::NotSupported { underlying_source: "test source" })
    }
}

#[test]
fn an_empty_pull_during_buffering_is_not_end_of_stream() -> Result<(), Box<dyn std::error::Error>> {
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let source_release = Arc::clone(&release);
    let (finished, completion) = std::sync::mpsc::channel();
    let mut source = BufferedAudioSource::open(move || {
        Ok(GatedSource { position: 0, release: source_release, finished })
    })?;

    for _ in 0..PCM_BLOCK_SAMPLES {
        assert_eq!(source.next(), Some(0.25));
    }
    assert_eq!(source.next(), None);
    assert_eq!(source.state(), BufferState::Buffering);
    assert!(source.is_buffering());

    let (released, wake) = &*release;
    *released.lock().map_err(|_| AppError::Player("test gate poisoned".to_owned()))? = true;
    wake.notify_one();
    completion.recv_timeout(Duration::from_secs(1))?;

    assert_eq!(source.next(), Some(0.75));
    assert_eq!(source.state(), BufferState::Playing);
    Ok(())
}
