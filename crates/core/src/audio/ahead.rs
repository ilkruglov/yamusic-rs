//! Звук декодируется заранее в своём потоке, а аудиопоток только забирает готовые сэмплы:
//! когда процессор занят, декодер и эквалайзер не успевали внутри колбэка, и звук хрипел (#47).

use rodio::source::SeekError;
use rodio::Source;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::Resampler as _;
use rubato::{Async, FixedAsync, Indexing, SincInterpolationParameters, WindowFunction};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver};
use std::sync::{Arc, Mutex};
use std::thread::{self, Thread};
use std::time::Duration;

/// Сэмплов в одной порции.
const CHUNK: usize = 1024;
/// Сколько звука держать готовым. Больше — дольше доходят правки эквалайзера.
const AHEAD: Duration = Duration::from_millis(250);

struct Shared {
    /// Растёт при каждой перемотке: порции со старым номером выбрасываются.
    gen: AtomicU64,
    closed: AtomicBool,
}

pub struct Ahead<S> {
    resampler: Arc<Mutex<Resampler<S>>>,
    shared: Arc<Shared>,
    rx: Receiver<(u64, Vec<f32>)>,
    worker: Thread,
    chunk: Vec<f32>,
    at: usize,
    ended: bool,
    channels: u16,
    rate: u32,
    total: Option<Duration>,
}

impl<S: Source<Item = f32> + Send + 'static> Ahead<S> {
    pub fn new(inner: S, output_rate: u32) -> Self {
        let (channels, total) = (inner.channels(), inner.total_duration());
        let per_sec = output_rate as usize * channels.max(1) as usize;
        let (tx, rx) = sync_channel((per_sec * AHEAD.as_millis() as usize / 1000 / CHUNK).max(2));
        // Очередь rodio делит бесконечный источник на короткие кадры. Пересчитываем
        // частоту до очереди, чтобы микшер не сбрасывал фазу на каждой границе.
        let resampler = Arc::new(Mutex::new(Resampler::new(inner, output_rate)));
        let shared = Arc::new(Shared { gen: AtomicU64::new(0), closed: AtomicBool::new(false) });
        let (src, sh) = (resampler.clone(), shared.clone());
        let worker = thread::Builder::new()
            .name("decode".into())
            .spawn(move || loop {
                let (gen, chunk) = {
                    let mut resampler = src.lock().unwrap();
                    let samples = resampler.by_ref().take(CHUNK).collect::<Vec<f32>>();
                    (sh.gen.load(Ordering::SeqCst), samples)
                };
                let end = chunk.is_empty();
                if tx.send((gen, chunk)).is_err() {
                    return;
                }
                // Конец трека: ждём перемотку назад или закрытия.
                while end && sh.gen.load(Ordering::SeqCst) == gen {
                    if sh.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    thread::park_timeout(Duration::from_millis(200));
                }
            })
            .expect("decode thread")
            .thread()
            .clone();
        Ahead { resampler, shared, rx, worker, chunk: Vec::new(), at: 0, ended: false, channels, rate: output_rate, total }
    }
}

impl<S> Drop for Ahead<S> {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        self.worker.unpark();
    }
}

impl<S> Iterator for Ahead<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.ended { return None; }
        loop {
            if let Some(&x) = self.chunk.get(self.at) {
                self.at += 1;
                return Some(x);
            }
            let (gen, chunk) = self.rx.recv().ok()?;
            if gen != self.shared.gen.load(Ordering::SeqCst) {
                continue;
            }
            if chunk.is_empty() {
                self.ended = true;
                return None;
            }
            self.chunk = chunk;
            self.at = 0;
        }
    }
}

impl<S: Source<Item = f32>> Source for Ahead<S> {
    fn current_frame_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> u16 {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        let res = {
            let mut resampler = self.resampler.lock().unwrap();
            let res = resampler.seek(pos);
            self.shared.gen.fetch_add(1, Ordering::SeqCst);
            res
        };
        self.chunk.clear();
        self.at = 0;
        self.ended = false;
        self.worker.unpark();
        res
    }
}

/// Сколько кадров входа отдавать sinc за один вызов. Выход короче или длиннее
/// в зависимости от отношения частот.
const INPUT_CHUNK: usize = 256;

/// Оконный sinc. При совпадении частот фильтр не строится и сэмплы идут как есть.
///
/// Задержка фильтра в начале отбрасывается, в конце добирается тишиной, чтобы
/// длина совпала с отношением частот. Перемотка сбрасывает состояние фильтра.
struct Resampler<S> {
    source: S,
    sinc: Option<Async<f32>>,
    input_rate: u32,
    output_rate: u32,
    channels: usize,
    /// Кадров выхода, которые sinc задерживает. Столько первых кадров выбрасываем.
    delay: usize,
    input: Vec<f32>,
    scratch: Vec<f32>,
    output: Vec<f32>,
    pending: Vec<f32>,
    pending_at: usize,
    skip: usize,
    frames_in: usize,
    emitted: usize,
    input_done: bool,
    finished: bool,
    silence_pumps: u8,
}

impl<S: Source<Item = f32>> Resampler<S> {
    fn new(source: S, output_rate: u32) -> Self {
        let channels = usize::from(source.channels());
        let input_rate = source.sample_rate();
        let same = input_rate == output_rate || input_rate == 0 || output_rate == 0 || channels == 0;
        let sinc = if same {
            None
        } else {
            // 128 отсчётов и таблица на 128 долей: для обычного 44.1 → 48 кГц этого
            // достаточно. Таблица — десятки килобайт и живёт, только пока играет трек.
            let params = SincInterpolationParameters::new(128, WindowFunction::BlackmanHarris2);
            Some(
                Async::<f32>::new_sinc(
                    f64::from(output_rate) / f64::from(input_rate),
                    1.0,
                    &params,
                    INPUT_CHUNK,
                    channels,
                    FixedAsync::Input,
                )
                .expect("параметры ресемплера корректны"),
            )
        };
        let delay = sinc.as_ref().map(|sinc| sinc.output_delay()).unwrap_or(0);
        Self {
            source,
            sinc,
            input_rate,
            output_rate,
            channels,
            delay,
            input: Vec::new(),
            scratch: Vec::new(),
            output: Vec::new(),
            pending: Vec::new(),
            pending_at: 0,
            skip: delay,
            frames_in: 0,
            emitted: 0,
            input_done: false,
            finished: false,
            silence_pumps: 0,
        }
    }

    fn seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.source.try_seek(pos)?;
        if let Some(sinc) = self.sinc.as_mut() {
            sinc.reset();
        }
        self.input.clear();
        self.pending.clear();
        self.pending_at = 0;
        self.skip = self.delay;
        self.frames_in = 0;
        self.emitted = 0;
        self.input_done = false;
        self.finished = false;
        self.silence_pumps = 0;
        Ok(())
    }

    fn expected_frames(&self) -> usize {
        if self.input_rate == 0 {
            return 0;
        }
        (self.frames_in as u128 * u128::from(self.output_rate)).div_ceil(u128::from(self.input_rate)) as usize
    }

    fn read_frame(&mut self) -> bool {
        let start = self.input.len();
        for _ in 0..self.channels {
            match self.source.next() {
                Some(sample) => self.input.push(sample),
                None => {
                    self.input.truncate(start);
                    return false;
                }
            }
        }
        self.frames_in += 1;
        true
    }

    /// Один вызов sinc. `partial` — кадры входа, если их меньше порции, или 0, чтобы добрать хвост тишиной.
    fn convert(&mut self, frames: usize, partial: Option<usize>) -> bool {
        let channels = self.channels;
        let out_frames = {
            let Some(sinc) = self.sinc.as_ref() else {
                self.finished = true;
                return false;
            };
            sinc.output_frames_next()
        };
        if out_frames == 0 {
            self.finished = true;
            return false;
        }
        let mut input_buf = std::mem::take(&mut self.scratch);
        input_buf.clear();
        input_buf.extend_from_slice(&self.input[..frames * channels]);
        let mut output_buf = std::mem::take(&mut self.output);
        output_buf.resize(out_frames * channels, 0.0);
        let indexing = Indexing { partial_len: partial, ..Indexing::default() };
        let result = {
            let sinc = self.sinc.as_mut().expect("фильтр уже построен");
            let input = InterleavedSlice::new(&input_buf, channels, frames).expect("вход ресемплера");
            let mut output =
                InterleavedSlice::new_mut(&mut output_buf, channels, out_frames).expect("выход ресемплера");
            sinc.process_into_buffer(&input, &mut output, Some(&indexing))
        };
        self.scratch = input_buf;
        self.output = output_buf;
        let (consumed, written) = match result {
            Ok(counts) => counts,
            Err(error) => {
                crate::config::log(format!("ресемплер: {error}"));
                self.finished = true;
                return false;
            }
        };
        let drop_samples = consumed * channels;
        if drop_samples >= self.input.len() {
            self.input.clear();
        } else {
            self.input.drain(..drop_samples);
        }
        self.enqueue(written);
        if written == 0 && consumed == 0 {
            self.finished = true;
            return false;
        }
        true
    }

    fn enqueue(&mut self, written: usize) {
        let channels = self.channels;
        for frame in 0..written {
            if self.skip > 0 {
                self.skip -= 1;
                continue;
            }
            if self.input_done && self.emitted >= self.expected_frames() {
                self.finished = true;
                return;
            }
            let base = frame * channels;
            for channel in 0..channels {
                self.pending.push(self.output[base + channel]);
            }
            self.emitted += 1;
        }
    }

    fn pump(&mut self) -> bool {
        if self.finished {
            return false;
        }
        let need = match self.sinc.as_ref() {
            Some(sinc) => sinc.input_frames_next(),
            None => {
                self.finished = true;
                return false;
            }
        };
        if need == 0 {
            self.finished = true;
            return false;
        }
        while self.input.len() < need * self.channels && !self.input_done {
            if !self.read_frame() {
                self.input_done = true;
            }
        }
        let ready = self.input.len() / self.channels;
        if ready >= need {
            return self.convert(need, None);
        }
        if ready > 0 {
            return self.convert(ready, Some(ready));
        }
        if self.frames_in == 0 || self.emitted >= self.expected_frames() {
            self.finished = true;
            return false;
        }
        self.silence_pumps += 1;
        if self.silence_pumps > 32 {
            self.finished = true;
            return false;
        }
        self.convert(0, Some(0))
    }
}

impl<S: Source<Item = f32>> Iterator for Resampler<S> {
    type Item = f32;

    fn next(&mut self) -> Option<f32> {
        if self.sinc.is_none() {
            return self.source.next();
        }
        loop {
            if self.pending_at < self.pending.len() {
                let sample = self.pending[self.pending_at];
                self.pending_at += 1;
                if self.pending_at == self.pending.len() {
                    self.pending.clear();
                    self.pending_at = 0;
                }
                return Some(sample);
            }
            if !self.pump() {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn stereo_ramp() -> rodio::buffer::SamplesBuffer<f32> {
        let samples: Vec<_> = (0..4096).flat_map(|frame| {
            let value = frame as f32 / 4096.0;
            [value, -value]
        }).collect();
        rodio::buffer::SamplesBuffer::new(2, 44_100, samples)
    }

    #[test]
    fn resampling_preserves_duration_and_continuity_through_the_queue() {
        for rate in [192_000, 48_000, 44_100, 32_000] {
            let (input, mut queue) = rodio::queue::queue(false);
            input.append(Ahead::new(stereo_ramp(), rate));
            // Очередь забирает первый кадр, пока сообщаются параметры источника.
            let first = queue.next().unwrap();
            let second = queue.next().unwrap();
            assert!((first + second).abs() < 1e-4, "каналы разъехались при {rate} Гц");
            if rate == 44_100 {
                assert_eq!(first, 0.0);
                assert_eq!(second, 0.0);
            } else {
                // Рампа начинается с нуля, после среза задержки sinc первые сэмплы рядом с нулём.
                assert!(first.abs() < 1e-2 && second.abs() < 1e-2, "{first} {second} при {rate} Гц");
            }

            let mut output = rodio::source::UniformSourceIterator::<_, f32>::new(queue, 2, rate);
            // Читаем по одному сэмплу, как в микшере: size_hint в rodio 0.20
            // для пустого буфера посреди стереокадра возвращает неверную оценку.
            let played: Vec<_> = std::iter::from_fn(|| output.next()).collect();
            let expected = ((4096 * rate as usize).div_ceil(44_100) - 1) * 2;
            assert_eq!(played.len(), expected, "длительность при {rate} Гц");
            let (frames, rest) = played.as_chunks::<2>();
            assert!(rest.is_empty(), "оборванный кадр при {rate} Гц");
            let slope = 44_100.0 / rate as f32 / 4096.0;
            // У краёв sinc видит тишину за пределами рампы и слегка звенит. Середина должна идти ровно.
            let start = if rate == 44_100 { 0 } else { frames.len() / 10 };
            let end = if rate == 44_100 { frames.len() } else { frames.len() * 9 / 10 };
            for (previous, next) in frames[start..end].windows(2).map(|pair| (&pair[0], &pair[1])) {
                let step = slope * if rate == 44_100 { 1.0 } else { 3.0 } + 1e-4;
                assert!((next[0] - previous[0]).abs() < step, "разрыв при {rate} Гц");
                assert!((next[0] + next[1]).abs() < 1e-5, "каналы при {rate} Гц");
            }
            if rate == 44_100 {
                for (index, frame) in frames.iter().enumerate() {
                    let value = (index + 1) as f32 / 4096.0;
                    assert_eq!(frame[0], value);
                    assert_eq!(frame[1], -value);
                }
            }
        }
    }

    #[test]
    fn resampling_starts_at_the_new_position_after_seek() {
        // Та же частота: фильтр не строится, позиция попадает в тот же сэмпл.
        let mut source = Ahead::new(stereo_ramp(), 44_100);
        assert!(source.by_ref().nth(1257).is_some());
        source.try_seek(Duration::from_millis(20)).unwrap();
        let frame = 882.0 / 4096.0;
        assert_eq!(source.next(), Some(frame));
        assert_eq!(source.next(), Some(-frame));
        assert!((source.next().unwrap() - 883.0 / 4096.0).abs() < 1e-6);

        // Полсекунды тишины, потом полсекунды постоянного уровня.
        // Перемотка обязана сбросить фильтр: из «громкой» части назад в тишину.
        let mut samples = Vec::with_capacity(44_100 * 2);
        for frame in 0..44_100 {
            let value = if frame < 22_050 { 0.0 } else { 0.5 };
            samples.extend([value, value]);
        }
        let stepped = rodio::buffer::SamplesBuffer::new(2, 44_100, samples);
        let mut source = Ahead::new(stepped, 48_000);
        // Доигрываем до постоянного уровня, затем возвращаемся в тишину.
        assert!(source.by_ref().nth(48_000).is_some());
        source.try_seek(Duration::from_millis(100)).unwrap();
        // Длины фильтра хватает, чтобы хвост прежней позиции затух, а скачок впереди ещё далеко.
        let settled: Vec<f32> = source.by_ref().skip(400).take(2).collect();
        assert!(settled.iter().all(|sample| sample.abs() < 1e-3), "после перемотки в тишину: {settled:?}");
        source.try_seek(Duration::from_millis(600)).unwrap();
        let settled: Vec<f32> = source.by_ref().skip(400).take(2).collect();
        assert!(
            settled.iter().all(|sample| (sample - 0.5).abs() < 1e-2),
            "после перемотки в сигнал: {settled:?}"
        );
    }

    #[test]
    fn sinc_keeps_a_low_tone_and_rejects_one_above_the_new_nyquist() {
        let kept = play_sine(44_100, 48_000, 1000.0, 8_192);
        let (frames, _) = kept.as_chunks::<2>();
        let middle = &frames[frames.len() / 4..frames.len() * 3 / 4];
        let peak = middle.iter().fold(0.0f32, |peak, frame| peak.max(frame[0].abs()));
        let power = middle.iter().map(|frame| frame[0] * frame[0]).sum::<f32>() / middle.len() as f32;
        assert!((peak - 1.0).abs() < 0.02, "амплитуда 1 кГц: {peak}");
        assert!((power - 0.5).abs() < 0.02, "мощность 1 кГц: {power}");

        // 20 кГц не проходит в 32 кГц (Найквист 16 кГц). Линейный пересчёт оставлял бы громкий алиас.
        let rejected = play_sine(44_100, 32_000, 20_000.0, 8_192);
        let (frames, _) = rejected.as_chunks::<2>();
        let middle = &frames[frames.len() / 4..frames.len() * 3 / 4];
        let peak = middle.iter().fold(0.0f32, |peak, frame| peak.max(frame[0].abs()));
        assert!(peak < 0.01, "алиас 20 кГц: {peak}");
    }

    fn play_sine(input_rate: u32, output_rate: u32, freq: f32, frames: usize) -> Vec<f32> {
        let samples: Vec<f32> = (0..frames)
            .flat_map(|frame| {
                let value = (std::f32::consts::TAU * freq * frame as f32 / input_rate as f32).sin();
                [value, -value]
            })
            .collect();
        let source = rodio::buffer::SamplesBuffer::new(2, input_rate, samples);
        Resampler::new(source, output_rate).collect()
    }

    #[test]
    fn resampling_a_finished_track_returns_and_seek_can_replay_it() {
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let samples = rodio::buffer::SamplesBuffer::new(1, 48_000, vec![0.5f32; 16]);
            let mut src = rodio::source::UniformSourceIterator::<_, f32>::new(Ahead::new(samples, 48_000), 1, 48_000);
            assert_eq!(src.by_ref().count(), 16);
            assert_eq!(src.next(), None);
            src.try_seek(Duration::ZERO).unwrap();
            tx.send(src.next()).unwrap();
        });
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), Some(0.5));
    }
}
