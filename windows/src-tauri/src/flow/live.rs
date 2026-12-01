// Live transcription: while you speak, the finished stretches of the take go to
// Parakeet one by one, so letting go leaves only the last few seconds to do.
//
// Before (01/12/2026), the whole take waited for the key to come up: a three
// minute dictation then took one to three minutes more before its words came
// (log: "172.4s of audio … 445 words in 180.7s"). Arthur: "start decoding what
// I said as I'm saying it". The cuts fall in the quietest 100 ms, as the model's
// own splitting of long audio does (audio::split_for_model), so the words are
// the same; the newest second is never cut, a word may be under way there.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::speech::{self, audio};

const SR: usize = speech::SAMPLE_RATE as usize;
/// A stretch goes to the model once this much new audio is waiting.
const READY: usize = SR * 14;
/// The shortest stretch cut off (a cut is looked for after it).
const SHORTEST: usize = SR * 8;
/// The longest stretch given at once.
const LONGEST: usize = SR * 25;
/// The newest audio is left alone: a word may be under way there.
const KEEP_BACK: usize = SR;
/// Below this loudness a stretch is silence: nothing to ask the model.
const SILENT: f32 = 0.004;

#[derive(Default)]
struct Done {
    /// Samples already turned into words (from the start of the take).
    upto: usize,
    text: String,
}

pub struct Live {
    stop: Arc<AtomicBool>,
    done: Arc<Mutex<Done>>,
    handle: Option<JoinHandle<()>>,
}

impl Live {
    pub fn start(take: Arc<Mutex<audio::Take>>) -> Live {
        let stop = Arc::new(AtomicBool::new(false));
        let done = Arc::new(Mutex::new(Done::default()));
        let (stop2, done2) = (stop.clone(), done.clone());
        let handle = std::thread::Builder::new()
            .name("flow-live".into())
            .spawn(move || work(take, stop2, done2))
            .ok();
        Live { stop, done, handle }
    }

    /// Waits for the stretch the model is on (if any), then gives how many samples are already
    /// words, and those words.
    pub fn finish(mut self) -> (usize, String) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        let mut d = self.done.lock().unwrap();
        (d.upto, std::mem::take(&mut d.text))
    }
}

impl Drop for Live {
    /// A cancelled dictation: the thread stops after its current stretch.
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn work(take: Arc<Mutex<audio::Take>>, stop: Arc<AtomicBool>, done: Arc<Mutex<Done>>) {
    let mut upto = 0usize;
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(300));
        let chunk = {
            let t = take.lock().unwrap();
            match cut_point(&t.samples, upto) {
                Some(cut) => t.samples[upto..cut].to_vec(),
                None => continue,
            }
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let loud = chunk.iter().fold(0f32, |m, &s| m.max(s.abs())) >= SILENT;
        let text = if loud {
            // None: the model is missing. The end of the dictation says so; nothing is lost here.
            match speech::transcribe(&chunk) {
                Some(t) => t.text.trim().to_string(),
                None => break,
            }
        } else {
            String::new()
        };
        upto += chunk.len();
        let mut d = done.lock().unwrap();
        d.upto = upto;
        if !text.is_empty() {
            if !d.text.is_empty() {
                d.text.push(' ');
            }
            d.text.push_str(&text);
        }
    }
}

/// Where to cut the audio after `from`, once enough is waiting: the quietest 100 ms between
/// `SHORTEST` and the newest second (never more than `LONGEST` on).
fn cut_point(samples: &[f32], from: usize) -> Option<usize> {
    let len = samples.len();
    if len < from + READY + KEEP_BACK {
        return None;
    }
    let end = (len - KEEP_BACK).min(from + LONGEST);
    let window = SR / 10;
    let mut best = end;
    let mut best_energy = f64::MAX;
    let mut at = from + SHORTEST;
    while at + window <= end {
        let e: f64 = samples[at..at + window].iter().map(|&s| (s as f64) * (s as f64)).sum();
        if e < best_energy {
            best_energy = e;
            best = at + window / 2;
        }
        at += window / 2;
    }
    Some(best)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Speech-like noise with a pause of silence at `pause` seconds.
    fn talk(seconds: f64, pause: f64) -> Vec<f32> {
        let n = (seconds * SR as f64) as usize;
        let (p0, p1) = ((pause * SR as f64) as usize, ((pause + 0.3) * SR as f64) as usize);
        (0..n).map(|i| if i >= p0 && i < p1 { 0.0 } else { ((i as f32) * 0.37).sin() * 0.3 }).collect()
    }

    #[test]
    fn waits_until_enough_is_said() {
        assert_eq!(cut_point(&talk(10.0, 5.0), 0), None);
    }

    #[test]
    fn cuts_in_the_pause() {
        let s = talk(20.0, 11.0);
        let cut = cut_point(&s, 0).unwrap();
        assert!(cut >= 11 * SR && cut <= (11.3 * SR as f64) as usize, "cut at {}", cut as f64 / SR as f64);
    }

    #[test]
    fn never_cuts_the_newest_second() {
        let s = talk(60.0, 59.5);
        let cut = cut_point(&s, 0).unwrap();
        assert!(cut <= LONGEST && cut <= s.len() - KEEP_BACK);
    }
}
