//! 纯 Rust 音频切片：**任意可解码的音频 → 单声道 16 kHz WAV 切片**。
//!
//! 用途：`plugins/lecture` 把课堂录音切成小段送 ASR（OpenAI 兼容接口），
//! 原本依赖 `ffmpeg -f segment`。这里用 symphonia 解码 + 线性重采样，
//! 直接写 WAV —— **不需要外部二进制，也不需要 MP3 编码器**（ASR 都收 WAV）。
//!
//! 格式支持取决于 symphonia：mp3 / aac(m4a) / flac / ogg-vorbis / wav。
//! AMR/SILK（QQ 语音的少数格式）不在其中——调用方应在 `ffmpeg` 存在时优先用它，
//! 只有它不可用才回退到这里，回退失败时如实报错。
//!
//! 内存：按「一片」累积，不把整段录音读进内存（1 小时录音也只占一片的缓冲）。

use std::fs::File;
use std::io::{BufWriter, Seek, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use symphonia::core::audio::{AudioBufferRef, SampleBuffer};
use symphonia::core::codecs::{CODEC_TYPE_NULL, DecoderOptions};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

/// 目标采样率（与 ASR 习惯一致）。
pub const TARGET_RATE: u32 = 16_000;

/// 切片结果：按文件名排序的 WAV 列表。
#[derive(Debug, Clone)]
pub struct SliceReport {
    pub slices: Vec<PathBuf>,
    pub source_rate: u32,
    pub source_channels: u16,
    pub duration_secs: f64,
}

/// 读取音频时长（秒），不需要外部 `ffprobe`。
///
/// 先看容器头里声明的帧数/采样率；没有声明（部分流式格式）才逐包解码计数。
/// 读不到（格式不支持/文件损坏）返回 `None`，由调用方按「不知道」处理。
pub fn probe_duration_secs(input: &Path) -> Option<f64> {
    let file = File::open(input).ok()?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = input.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    let mut format = probed.format;
    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)?;
    let track_id = track.id;
    let params = &track.codec_params;
    let rate = params.sample_rate?;
    if rate == 0 {
        return None;
    }
    if let Some(frames) = params.n_frames
        && frames > 0
    {
        return Some(frames as f64 / f64::from(rate));
    }

    // 头里没写帧数：解码计数（不保存样本，只累计）。
    let mut decoder = symphonia::default::get_codecs()
        .make(params, &DecoderOptions::default())
        .ok()?;
    let mut frames: u64 = 0;
    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => return None,
        };
        if packet.track_id() != track_id {
            continue;
        }
        match decoder.decode(&packet) {
            Ok(decoded) => frames += decoded.frames() as u64,
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => return None,
        }
    }
    (frames > 0).then(|| frames as f64 / f64::from(rate))
}

/// 把 `input` 切成每段 `slice_secs` 秒的单声道 16k WAV，文件名 `slice000.wav`…
///
/// `slice_secs == 0` 视为不切（整段一个文件）。
pub fn slice_to_wav(input: &Path, out_dir: &Path, slice_secs: u64) -> Result<SliceReport> {
    std::fs::create_dir_all(out_dir)
        .with_context(|| format!("创建切片目录失败：{}", out_dir.display()))?;
    let file = File::open(input).with_context(|| format!("打开音频失败：{}", input.display()))?;
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = input.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .with_context(|| format!("无法识别音频格式：{}", input.display()))?;
    let mut format = probed.format;

    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec != CODEC_TYPE_NULL)
        .context("音频里没有可解码的轨道")?;
    let track_id = track.id;
    let source_rate = track.codec_params.sample_rate.unwrap_or(0);
    let source_channels = track.codec_params.channels.map(|c| c.count()).unwrap_or(1) as u16;
    if source_rate == 0 {
        bail!("解码器没有给出采样率，无法切片（{}）", input.display());
    }

    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .context("找不到该音频格式的解码器")?;

    let slice_samples = if slice_secs == 0 {
        usize::MAX
    } else {
        (TARGET_RATE as u64 * slice_secs) as usize
    };
    let mut output = ChunkWriter::new(out_dir)?;
    let mut resampler = LinearResampler::new(source_rate, TARGET_RATE);
    let mut buffer = Vec::<f32>::new();
    let mut total_samples: u64 = 0;

    loop {
        let packet = match format.next_packet() {
            Ok(packet) => packet,
            Err(SymphoniaError::IoError(error))
                if error.kind() == std::io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(SymphoniaError::ResetRequired) => {
                bail!("音频流在解码中途重置，暂不支持（{}）", input.display())
            }
            Err(error) => return Err(error).context("读取音频包失败"),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(decoded) => decoded,
            // 损坏包跳过：长录音里偶尔有一两个坏帧，不该整段失败。
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(error) => return Err(error).context("解码音频失败"),
        };
        let samples = to_mono(&decoded);
        total_samples += samples.len() as u64;

        buffer.clear();
        resampler.push(&samples, &mut buffer);
        for sample in &buffer {
            output.push(*sample)?;
            if output.len() >= slice_samples {
                output.finish()?;
            }
        }
    }
    output.finish()?;

    let mut slices = output.files;
    slices.sort();
    if slices.is_empty() {
        bail!("没有解码出任何音频样本（{}）", input.display());
    }
    Ok(SliceReport {
        slices,
        source_rate,
        source_channels,
        duration_secs: total_samples as f64 / f64::from(source_rate),
    })
}

/// 解码后的任意布局 → 单声道 f32（多声道取平均）。
fn to_mono(decoded: &AudioBufferRef<'_>) -> Vec<f32> {
    let channels = decoded.spec().channels.count();
    let frames = decoded.frames();
    let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, *decoded.spec());
    buffer.copy_interleaved_ref(decoded.clone());
    let interleaved = buffer.samples();
    if channels <= 1 {
        return interleaved.to_vec();
    }
    let mut mono = Vec::with_capacity(frames);
    for frame in interleaved.chunks_exact(channels) {
        mono.push(frame.iter().sum::<f32>() / channels as f32);
    }
    mono
}

/// 线性插值重采样（跨包保持相位与上一帧，避免每包接缝爆音）。
struct LinearResampler {
    step: f64,
    position: f64,
    previous: Option<f32>,
}

impl LinearResampler {
    fn new(source_rate: u32, target_rate: u32) -> Self {
        Self {
            step: f64::from(source_rate) / f64::from(target_rate),
            position: 0.0,
            previous: None,
        }
    }

    fn push(&mut self, input: &[f32], output: &mut Vec<f32>) {
        if input.is_empty() {
            return;
        }
        let mut index = self.position.floor() as usize;
        let mut frac = self.position - index as f64;
        while index < input.len() {
            let current = input[index];
            let next = input.get(index + 1).copied();
            let value = match (self.previous, next) {
                (_, Some(next)) => current + (next - current) * frac as f32,
                (Some(previous), None) => {
                    // 包尾：与下一包首样本之间先按上一包最后一个值近似。
                    let _ = previous;
                    current
                }
                (None, None) => current,
            };
            output.push(value);
            self.position += self.step;
            index = self.position.floor() as usize;
            frac = self.position - index as f64;
        }
        self.position -= input.len() as f64;
        self.previous = input.last().copied();
    }
}

/// 按片写 WAV（PCM s16le, mono, 16k）；每片写完回填头里的长度。
struct ChunkWriter {
    dir: PathBuf,
    files: Vec<PathBuf>,
    current: Option<(PathBuf, BufWriter<File>, u32)>,
}

impl ChunkWriter {
    fn new(dir: &Path) -> Result<Self> {
        Ok(Self {
            dir: dir.to_path_buf(),
            files: Vec::new(),
            current: None,
        })
    }

    fn len(&self) -> usize {
        self.current
            .as_ref()
            .map(|(_, _, len)| *len as usize)
            .unwrap_or(0)
    }

    fn push(&mut self, sample: f32) -> Result<()> {
        if self.current.is_none() {
            self.start()?;
        }
        let (_, writer, len) = self.current.as_mut().expect("刚创建");
        writer.write_all(&to_i16(sample).to_le_bytes())?;
        *len += 1;
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        self.finish()?;
        let index = self.files.len();
        let path = self.dir.join(format!("slice{index:03}.wav"));
        let file =
            File::create(&path).with_context(|| format!("创建切片失败：{}", path.display()))?;
        let mut writer = BufWriter::new(file);
        write_wav_header(&mut writer, 0)?;
        self.files.push(path.clone());
        self.current = Some((path, writer, 0));
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let Some((path, mut writer, samples)) = self.current.take() else {
            return Ok(());
        };
        if samples == 0 {
            drop(writer);
            let _ = std::fs::remove_file(&path);
            self.files.pop();
            return Ok(());
        }
        writer.flush()?;
        let mut file = writer.into_inner().map_err(|error| error.into_error())?;
        file.seek(std::io::SeekFrom::Start(0))?;
        write_wav_header(&mut file, samples)?;
        file.flush()?;
        Ok(())
    }
}

fn to_i16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)) as i16
}

/// 44 字节 WAV 头（PCM16 / mono / 16k）。
fn write_wav_header<W: Write>(writer: &mut W, samples: u32) -> Result<()> {
    let bytes_per_sample: u32 = 2;
    let data_len = samples * bytes_per_sample;
    let byte_rate = TARGET_RATE * bytes_per_sample;
    writer.write_all(b"RIFF")?;
    writer.write_all(&(36 + data_len).to_le_bytes())?;
    writer.write_all(b"WAVEfmt ")?;
    writer.write_all(&16u32.to_le_bytes())?;
    writer.write_all(&1u16.to_le_bytes())?; // PCM
    writer.write_all(&1u16.to_le_bytes())?; // mono
    writer.write_all(&TARGET_RATE.to_le_bytes())?;
    writer.write_all(&byte_rate.to_le_bytes())?;
    writer.write_all(&(bytes_per_sample as u16).to_le_bytes())?; // block align
    writer.write_all(&16u16.to_le_bytes())?; // bits per sample
    writer.write_all(b"data")?;
    writer.write_all(&data_len.to_le_bytes())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::TAU;

    /// 生成一个 PCM16 WAV 测试夹具（`channels` 声道，`rate` 采样率）。
    fn write_fixture(path: &Path, rate: u32, channels: u16, seconds: f64) {
        let frames = (f64::from(rate) * seconds) as u32;
        let data_len = frames * channels as u32 * 2;
        let mut file = File::create(path).unwrap();
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + data_len).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt ").unwrap();
        file.write_all(&16u32.to_le_bytes()).unwrap();
        file.write_all(&1u16.to_le_bytes()).unwrap();
        file.write_all(&channels.to_le_bytes()).unwrap();
        file.write_all(&rate.to_le_bytes()).unwrap();
        file.write_all(&(rate * channels as u32 * 2).to_le_bytes())
            .unwrap();
        file.write_all(&(channels * 2).to_le_bytes()).unwrap();
        file.write_all(&16u16.to_le_bytes()).unwrap();
        file.write_all(b"data").unwrap();
        file.write_all(&data_len.to_le_bytes()).unwrap();
        for frame in 0..frames {
            let value = (f64::from(frame) / f64::from(rate) * 440.0 * TAU).sin();
            let sample = (value * 0.5 * f64::from(i16::MAX)) as i16;
            for _ in 0..channels {
                file.write_all(&sample.to_le_bytes()).unwrap();
            }
        }
    }

    fn wav_info(path: &Path) -> (u32, u16, u32) {
        let bytes = std::fs::read(path).unwrap();
        assert_eq!(&bytes[0..4], b"RIFF");
        assert_eq!(&bytes[8..12], b"WAVE");
        let channels = u16::from_le_bytes([bytes[22], bytes[23]]);
        let rate = u32::from_le_bytes([bytes[24], bytes[25], bytes[26], bytes[27]]);
        let data = u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]);
        (rate, channels, data / 2 / u32::from(channels))
    }

    #[test]
    fn slices_wav_into_one_second_chunks_at_16k_mono() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("raw.wav");
        write_fixture(&input, 44_100, 2, 2.5);
        let out = dir.path().join("slices");

        let report = slice_to_wav(&input, &out, 1).unwrap();
        assert_eq!(report.slices.len(), 3, "2.5s / 1s = 3 片");
        assert_eq!(report.source_rate, 44_100);
        assert_eq!(report.source_channels, 2);
        for (index, slice) in report.slices.iter().enumerate() {
            let (rate, channels, frames) = wav_info(slice);
            assert_eq!(rate, TARGET_RATE, "第 {index} 片采样率");
            assert_eq!(channels, 1, "第 {index} 片声道数");
            if index < 2 {
                assert!(
                    (frames as i64 - 16_000).abs() <= 80,
                    "第 {index} 片应约 1 秒，实际 {frames} 帧"
                );
            } else {
                assert!(
                    (8_000..=16_000).contains(&frames),
                    "最后一片应是剩余部分，实际 {frames}"
                );
            }
        }
    }

    #[test]
    fn resamples_8k_stereo_to_16k_mono() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("raw.wav");
        write_fixture(&input, 8_000, 2, 2.0);
        let out = dir.path().join("slices");

        let report = slice_to_wav(&input, &out, 0).unwrap();
        assert_eq!(report.slices.len(), 1, "slice_secs=0 时整段一片");
        let (rate, channels, frames) = wav_info(&report.slices[0]);
        assert_eq!(rate, TARGET_RATE);
        assert_eq!(channels, 1);
        assert!(
            (31_700..=32_300).contains(&frames),
            "8k 2s → 16k 2s 应约 32000 帧，实际 {frames}"
        );
    }

    #[test]
    fn probes_duration_from_container_header() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("raw.wav");
        write_fixture(&input, 44_100, 1, 3.5);
        let seconds = probe_duration_secs(&input).expect("wav 时长应可读");
        assert!(
            (seconds - 3.5).abs() < 0.01,
            "时长应约 3.5s，实际 {seconds}"
        );
        assert!(probe_duration_secs(&dir.path().join("missing.wav")).is_none());
    }

    #[test]
    fn rejects_non_audio_input() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("nope.txt");
        std::fs::write(&input, b"not audio").unwrap();
        let error = slice_to_wav(&input, &dir.path().join("slices"), 1).unwrap_err();
        assert!(
            format!("{error:#}").contains("无法识别音频格式"),
            "错误信息要能定位：{error:#}"
        );
    }
}
