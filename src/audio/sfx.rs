use std::f32::consts::PI;
use std::fs;
use std::io::{Cursor, Read, Result as IoResult, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{anyhow, bail, Context, Result};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};
use serde::{Deserialize, Serialize};
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::{DecoderOptions, CODEC_TYPE_NULL};
use symphonia::core::errors::Error as SymphoniaError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSource, MediaSourceStream};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::audio::capture::DISCORD_SAMPLE_RATE;
use crate::dsp::params::SharedParams;
use crate::dsp::resampler::StereoResampler;

/// Web UI に一覧表示する音源メタデータ
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SfxClipInfo {
    pub id: String,
    pub name: String,
    pub category: String, // "ambience" | "sfx" | "file"
    pub duration_sec: f32,
    pub default_loop: bool,
}

#[derive(Clone)]
struct StoredClip {
    info: SfxClipInfo,
    samples_48k_mono: Arc<[f32]>,
}

/// 再生先 3D スロット種別
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SfxSlotKind {
    Ambience,
    Sfx,
}

enum SlotAction {
    Play {
        clip: Arc<[f32]>,
        looped: bool,
    },
    Stop,
}

struct EngineCommand {
    slot: SfxSlotKind,
    action: SlotAction,
}

/// オーディオスレッド側でゼロアロケーション再生を行う単一スロットプレイヤー
struct RealtimeClipPlayer {
    current_clip: Option<Arc<[f32]>>,
    pos: usize,
    looped: bool,
    stopping: bool,
    env_gain: f32,
    fade_step: f32,
}

impl RealtimeClipPlayer {
    fn new(sample_rate: f32) -> Self {
        // 8ms フェードイン・フェードアウトで切替・停止時のクリックノイズを完全防止
        let fade_samples = (sample_rate * 0.008).max(1.0);
        Self {
            current_clip: None,
            pos: 0,
            looped: false,
            stopping: false,
            env_gain: 0.0,
            fade_step: 1.0 / fade_samples,
        }
    }

    fn apply_action(&mut self, action: SlotAction) {
        match action {
            SlotAction::Play { clip, looped } => {
                if clip.is_empty() {
                    self.stopping = true;
                    return;
                }
                self.current_clip = Some(clip);
                self.pos = 0;
                self.looped = looped;
                self.stopping = false;
                self.env_gain = 0.0;
            }
            SlotAction::Stop => {
                self.stopping = true;
            }
        }
    }

    #[inline]
    fn is_playing(&self) -> bool {
        self.current_clip.is_some()
    }

    /// モノラルサンプル群を `out_mono` に書き出し、`最大ピーク振幅` を返す。未再生時は `0.0` で埋める。
    fn render_mono(&mut self, out_mono: &mut [f32], override_loop: Option<bool>) -> f32 {
        if let Some(lp) = override_loop {
            self.looped = lp;
        }

        let Some(clip) = &self.current_clip else {
            out_mono.fill(0.0);
            return 0.0;
        };

        let len = clip.len();
        if len == 0 {
            self.current_clip = None;
            out_mono.fill(0.0);
            return 0.0;
        }

        let mut peak = 0.0_f32;
        let mut finished = false;

        for out_s in out_mono.iter_mut() {
            if self.pos >= len {
                if self.looped && !self.stopping {
                    self.pos = 0;
                } else {
                    finished = true;
                    *out_s = 0.0;
                    continue;
                }
            }

            if self.stopping {
                self.env_gain = (self.env_gain - self.fade_step).max(0.0);
                if self.env_gain <= 0.0 {
                    finished = true;
                    *out_s = 0.0;
                    continue;
                }
            } else {
                // ワンショット終端 8ms でも滑らかにフェードアウト
                let remain = len.saturating_sub(self.pos);
                let tail_limit = (remain as f32 * self.fade_step).min(1.0);
                let target = if self.looped { 1.0 } else { tail_limit };
                if self.env_gain < target {
                    self.env_gain = (self.env_gain + self.fade_step).min(target);
                } else {
                    self.env_gain = target;
                }
            }

            let s = clip[self.pos] * self.env_gain;
            self.pos += 1;
            peak = peak.max(s.abs());
            *out_s = s;
        }

        if finished {
            self.current_clip = None;
            self.pos = 0;
            self.stopping = false;
            self.env_gain = 0.0;
        }

        peak
    }
}

/// メインオーディオスレッド（RealtimeMixer）が独占所有するロックフリー SFX/Ambience レンダラ
pub struct SfxMixerConsumer {
    cmd_cons: HeapCons<EngineCommand>,
    ambience_player: RealtimeClipPlayer,
    sfx_player: RealtimeClipPlayer,
}

impl SfxMixerConsumer {
    /// 保留中の再生・停止コマンドをロックフリーで消化する
    #[inline]
    pub fn poll_commands(&mut self) {
        while self.cmd_cons.occupied_len() > 0 {
            if let Some(cmd) = self.cmd_cons.try_pop() {
                match cmd.slot {
                    SfxSlotKind::Ambience => self.ambience_player.apply_action(cmd.action),
                    SfxSlotKind::Sfx => self.sfx_player.apply_action(cmd.action),
                }
            } else {
                break;
            }
        }
    }

    /// Ambience ループスロットのモノラル波形を取り出す `(再生中か, ピーク値)`
    #[inline]
    pub fn render_ambience(&mut self, out_mono: &mut [f32]) -> (bool, f32) {
        let peak = self.ambience_player.render_mono(out_mono, Some(true));
        (self.ambience_player.is_playing(), peak)
    }

    /// SFX スロットのモノラル波形を取り出す `(再生中か, ピーク値)`
    #[inline]
    pub fn render_sfx(&mut self, out_mono: &mut [f32], loop_enabled: bool) -> (bool, f32) {
        let peak = self.sfx_player.render_mono(out_mono, Some(loop_enabled));
        (self.sfx_player.is_playing(), peak)
    }
}

/// Web サーバー / コントロールプレーン側が保持する SFX バンク & 再生コントローラ
pub struct SfxController {
    sfx_dir: PathBuf,
    clips: RwLock<Vec<StoredClip>>,
    cmd_prod: Mutex<HeapProd<EngineCommand>>,
    params: Arc<SharedParams>,
}

/// SFX コントローラとオーディオスレッド用コンシューマのペアを生成する
pub fn create_sfx_engine(
    sfx_dir: PathBuf,
    params: Arc<SharedParams>,
) -> (Arc<SfxController>, SfxMixerConsumer) {
    let rb = HeapRb::<EngineCommand>::new(64);
    let (prod, cons) = rb.split();

    let mut initial_clips = generate_builtin_asmr_clips();
    if let Ok(loaded) = load_clips_from_dir(&sfx_dir) {
        initial_clips.extend(loaded);
    }

    let ctrl = Arc::new(SfxController {
        sfx_dir,
        clips: RwLock::new(initial_clips),
        cmd_prod: Mutex::new(prod),
        params,
    });

    let sr = DISCORD_SAMPLE_RATE as f32;
    let consumer = SfxMixerConsumer {
        cmd_cons: cons,
        ambience_player: RealtimeClipPlayer::new(sr),
        sfx_player: RealtimeClipPlayer::new(sr),
    };

    (ctrl, consumer)
}

impl SfxController {
    /// 登録済み全クリップの一覧情報を返す
    pub fn list_clips(&self) -> Vec<SfxClipInfo> {
        self.clips
            .read()
            .map(|g| g.iter().map(|c| c.info.clone()).collect())
            .unwrap_or_default()
    }

    /// `sfx/` フォルダを再スキャンして外部音声ファイルを再読み込みする
    pub fn rescan_directory(&self) -> Result<Vec<SfxClipInfo>> {
        let mut fresh = generate_builtin_asmr_clips();
        if !self.sfx_dir.exists() {
            let _ = fs::create_dir_all(&self.sfx_dir);
        }
        let external = load_clips_from_dir(&self.sfx_dir)?;
        fresh.extend(external);

        if let Ok(mut guard) = self.clips.write() {
            *guard = fresh;
        }
        Ok(self.list_clips())
    }

    /// Web UI からアップロードされた音声ファイル（WAV / MP3 / OGG / FLAC）を保存・デコード登録する
    pub fn import_uploaded_bytes(&self, file_name: &str, raw_bytes: Vec<u8>) -> Result<SfxClipInfo> {
        if raw_bytes.is_empty() {
            bail!("空のファイルは登録できません");
        }

        // 安全なファイル名へサニタイズ
        let safe_name: String = Path::new(file_name)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("uploaded_sound.wav")
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') || !c.is_ascii() {
                    c
                } else {
                    '_'
                }
            })
            .collect();

        let ext = Path::new(&safe_name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let mono_48k = decode_audio_bytes_to_mono_48k(raw_bytes.clone(), Some(&ext))
            .with_context(|| format!("音声ファイル '{}' のデコードに失敗しました", safe_name))?;

        // 次回起動時にも使えるよう sfx/ フォルダへ保存
        if fs::create_dir_all(&self.sfx_dir).is_ok() {
            let save_path = self.sfx_dir.join(&safe_name);
            let _ = fs::write(save_path, &raw_bytes);
        }

        let id = format!("file:{safe_name}");
        let duration_sec = mono_48k.len() as f32 / (DISCORD_SAMPLE_RATE as f32);
        let stem = Path::new(&safe_name)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or(&safe_name);

        let info = SfxClipInfo {
            id: id.clone(),
            name: format!("🎵 {stem}"),
            category: "file".to_string(),
            duration_sec,
            default_loop: duration_sec >= 6.0,
        };

        let stored = StoredClip {
            info: info.clone(),
            samples_48k_mono: Arc::from(mono_48k.into_boxed_slice()),
        };

        if let Ok(mut guard) = self.clips.write() {
            if let Some(existing) = guard.iter_mut().find(|c| c.info.id == id) {
                *existing = stored;
            } else {
                guard.push(stored);
            }
        }

        Ok(info)
    }

    /// 指定スロットで指定 ID の音源を再生開始する
    pub fn play(&self, slot: SfxSlotKind, clip_id: &str, looped: Option<bool>) -> Result<()> {
        let found = self
            .clips
            .read()
            .ok()
            .and_then(|g| g.iter().find(|c| c.info.id == clip_id).cloned())
            .ok_or_else(|| anyhow!("指定された音源 '{}' が見つかりません", clip_id))?;

        let use_loop = match slot {
            SfxSlotKind::Ambience => true,
            SfxSlotKind::Sfx => looped.unwrap_or(self.params.sfx_loop.load(std::sync::atomic::Ordering::Relaxed)),
        };

        if let Ok(mut prod) = self.cmd_prod.lock() {
            let _ = prod.try_push(EngineCommand {
                slot,
                action: SlotAction::Play {
                    clip: Arc::clone(&found.samples_48k_mono),
                    looped: use_loop,
                },
            });
        }

        match slot {
            SfxSlotKind::Ambience => self.params.set_active_ambience_id(found.info.id),
            SfxSlotKind::Sfx => self.params.set_active_sfx_id(found.info.id),
        }

        Ok(())
    }

    /// 指定スロットの再生をフェードアウト停止する
    pub fn stop(&self, slot: SfxSlotKind) {
        if let Ok(mut prod) = self.cmd_prod.lock() {
            let _ = prod.try_push(EngineCommand {
                slot,
                action: SlotAction::Stop,
            });
        }
        match slot {
            SfxSlotKind::Ambience => self.params.set_active_ambience_id(String::new()),
            SfxSlotKind::Sfx => self.params.set_active_sfx_id(String::new()),
        }
    }
}

/// インメモリバイト列を Symphonia へ渡すための MediaSource ラッパー
struct MemoryMediaSource {
    cursor: Cursor<Vec<u8>>,
    len: u64,
}

impl MemoryMediaSource {
    fn new(bytes: Vec<u8>) -> Self {
        let len = bytes.len() as u64;
        Self {
            cursor: Cursor::new(bytes),
            len,
        }
    }
}

impl Read for MemoryMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
        self.cursor.read(buf)
    }
}

impl Seek for MemoryMediaSource {
    fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
        self.cursor.seek(pos)
    }
}

impl MediaSource for MemoryMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

/// WAV / MP3 / OGG / FLAC バイト列をデコードし、48kHz モノラル f32 ベクタへ変換する
pub fn decode_audio_bytes_to_mono_48k(bytes: Vec<u8>, ext_hint: Option<&str>) -> Result<Vec<f32>> {
    let mut hint = Hint::new();
    if let Some(ext) = ext_hint {
        if !ext.is_empty() {
            hint.with_extension(ext);
        }
    }

    let mss = MediaSourceStream::new(Box::new(MemoryMediaSource::new(bytes)), Default::default());
    let probed = symphonia::default::get_probe()
        .format(
            &hint,
            mss,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .context("未対応の音声フォーマット、または破損したファイルです")?;

    let mut format = probed.format;
    let (track_id, codec_params) = {
        let track = format
            .tracks()
            .iter()
            .find(|t| t.codec_params.codec != CODEC_TYPE_NULL)
            .ok_or_else(|| anyhow!("有効な音声トラックが含まれていません"))?;
        (track.id, track.codec_params.clone())
    };

    let mut decoder = symphonia::default::get_codecs()
        .make(&codec_params, &DecoderOptions::default())
        .context("対応する音声デコーダが見つかりません")?;

    let mut sample_buf: Option<SampleBuffer<f32>> = None;
    let mut decoded_rate = DISCORD_SAMPLE_RATE;
    let mut stereo_interleaved = Vec::<f32>::new();

    // 最大 5分（48kHz × 300秒）で安全上限を設けてメモリ枯渇を防止
    let max_frames_limit = (DISCORD_SAMPLE_RATE as usize) * 300;

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymphoniaError::IoError(_)) => break,
            Err(SymphoniaError::ResetRequired) => break,
            Err(_) => continue,
        };

        if packet.track_id() != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(decoded) => {
                let spec = *decoded.spec();
                decoded_rate = spec.rate.max(8_000);
                let ch = spec.channels.count().max(1);
                let cap = decoded.capacity();

                let needs_realloc = sample_buf
                    .as_ref()
                    .map(|b| b.capacity() < cap)
                    .unwrap_or(true);
                if needs_realloc {
                    sample_buf = Some(SampleBuffer::<f32>::new(cap as u64, spec));
                }

                if let Some(buf) = &mut sample_buf {
                    buf.copy_interleaved_ref(decoded);
                    let raw = buf.samples();
                    for frame in raw.chunks_exact(ch) {
                        let mono = if ch == 1 {
                            frame[0]
                        } else {
                            0.5 * (frame[0] + frame[1])
                        };
                        stereo_interleaved.push(mono);
                        stereo_interleaved.push(mono);
                    }
                }

                if stereo_interleaved.len() / 2 >= max_frames_limit {
                    break;
                }
            }
            Err(SymphoniaError::DecodeError(_)) => continue,
            Err(_) => break,
        }
    }

    if stereo_interleaved.is_empty() {
        bail!("デコードされた音声サンプルが空でした");
    }

    // 48kHz へリサンプリングしてモノラル抽出
    let mut resampled_stereo = Vec::new();
    let mut resampler = StereoResampler::new(decoded_rate, DISCORD_SAMPLE_RATE);
    resampler.process(&stereo_interleaved, &mut resampled_stereo);

    let mut mono_48k = Vec::with_capacity(resampled_stereo.len() / 2);
    for pair in resampled_stereo.chunks_exact(2) {
        mono_48k.push(pair[0].clamp(-1.0, 1.0));
    }

    Ok(mono_48k)
}

fn load_clips_from_dir(dir: &Path) -> Result<Vec<StoredClip>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }

    let mut entries: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(|e| e.ok().map(|d| d.path()))
        .filter(|p| p.is_file())
        .collect();
    entries.sort();

    let mut clips = Vec::new();
    for path in entries {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        if !matches!(ext.as_str(), "wav" | "mp3" | "ogg" | "flac") {
            continue;
        }

        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("sound")
            .to_string();
        let stem = path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or(&file_name);

        match fs::read(&path).and_then(|bytes| {
            decode_audio_bytes_to_mono_48k(bytes, Some(&ext))
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
        }) {
            Ok(mono) => {
                let duration_sec = mono.len() as f32 / (DISCORD_SAMPLE_RATE as f32);
                clips.push(StoredClip {
                    info: SfxClipInfo {
                        id: format!("file:{file_name}"),
                        name: format!("🎵 {stem}"),
                        category: "file".to_string(),
                        duration_sec,
                        default_loop: duration_sec >= 6.0,
                    },
                    samples_48k_mono: Arc::from(mono.into_boxed_slice()),
                });
                tracing::info!("SFX 音源を読み込みました: {} ({:.1}s)", file_name, duration_sec);
            }
            Err(e) => {
                tracing::warn!("SFX ファイル {:?} の読み込みをスキップしました: {}", path, e);
            }
        }
    }

    Ok(clips)
}

/// 外部ファイルが無くても起動直後から 360° 空間演出を楽しめる内蔵プロシージャル ASMR 音源群を生成する
fn generate_builtin_asmr_clips() -> Vec<StoredClip> {
    let sr = DISCORD_SAMPLE_RATE as usize;

    // 決定論的疑似乱数生成器（Xorshift64）
    struct Rng(u64);
    impl Rng {
        fn next_f32_bipolar(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            let u = ((self.0 >> 40) as f32) * (1.0 / 16_777_216.0);
            u * 2.0 - 1.0
        }
        fn next_unit(&mut self) -> f32 {
            (self.next_f32_bipolar() + 1.0) * 0.5
        }
    }

    // 先頭と末尾を等電力クロスフェードして継ぎ目ゼロのシームレスループ波形を作るヘルパー
    let make_seamless = |mut raw: Vec<f32>, xfade_samples: usize| -> Vec<f32> {
        let xfade = xfade_samples.min(raw.len() / 4);
        let out_len = raw.len() - xfade;
        for i in 0..xfade {
            let t = (i as f32) / (xfade as f32);
            let fade_in = (t * 0.5 * PI).sin();
            let fade_out = (t * 0.5 * PI).cos();
            raw[i] = raw[i] * fade_in + raw[out_len + i] * fade_out;
        }
        raw.truncate(out_len);
        raw
    };

    // 1. 🌧️ 窓辺のやさしい雨音 (6秒シームレスループ)
    let rain_raw_len = sr * 6 + sr / 2;
    let mut rng_rain = Rng(0xA53D_2026_1111_u64);
    let mut rain = Vec::with_capacity(rain_raw_len);
    let mut pink_b0 = 0.0_f32;
    let mut pink_b1 = 0.0_f32;
    let mut pink_b2 = 0.0_f32;
    let mut drop_env = 0.0_f32;
    let mut lp_state = 0.0_f32;
    for _ in 0..rain_raw_len {
        let w = rng_rain.next_f32_bipolar();
        pink_b0 = 0.99765 * pink_b0 + w * 0.099046;
        pink_b1 = 0.96300 * pink_b1 + w * 0.2965164;
        pink_b2 = 0.57000 * pink_b2 + w * 1.0526913;
        let pink = (pink_b0 + pink_b1 + pink_b2 + w * 0.1848) * 0.07;

        // 微細な雨粒のしずく感
        if rng_rain.next_unit() < 0.0018 {
            drop_env += 0.14 * rng_rain.next_unit();
        }
        drop_env *= 0.986;
        let raw_sample = pink + w * drop_env;
        lp_state += 0.28 * (raw_sample - lp_state);
        rain.push((lp_state * 0.85).clamp(-0.95, 0.95));
    }
    let rain_loop = make_seamless(rain, sr / 2);

    // 2. 🔥 焚き火・暖炉のパチパチ音 (6秒シームレスループ)
    let mut rng_fire = Rng(0xB04F_12E0_9999_u64);
    let mut fire = Vec::with_capacity(rain_raw_len);
    let mut rumble_lp = 0.0_f32;
    let mut crackle_env = 0.0_f32;
    let mut crackle_bp = 0.0_f32;
    for i in 0..rain_raw_len {
        let w = rng_fire.next_f32_bipolar();
        // 炎の暖かい低域揺らぎ
        rumble_lp += 0.018 * (w - rumble_lp);
        let lfo = 0.75 + 0.25 * (2.0 * PI * 0.6 * (i as f32 / sr as f32)).sin();

        // 薪が爆ぜるパチパチ音
        if rng_fire.next_unit() < 0.00045 {
            crackle_env = 0.35 + 0.45 * rng_fire.next_unit();
        }
        crackle_env *= 0.972;
        let burst = w * crackle_env;
        crackle_bp += 0.42 * (burst - crackle_bp);
        let hp_crackle = burst - crackle_bp * 0.65;

        let s = rumble_lp * 1.8 * lfo + hp_crackle * 0.55;
        fire.push(s.clamp(-0.95, 0.95));
    }
    let fire_loop = make_seamless(fire, sr / 2);

    // 3. 🫧 耳元タッピング & 炭酸バブル (5秒シームレスループ)
    let bub_raw_len = sr * 5 + sr / 2;
    let mut rng_bub = Rng(0xC0C0_BABA_7777_u64);
    let mut bubbles = vec![0.0_f32; bub_raw_len];
    let mut idx = 1200usize;
    while idx + 2400 < bub_raw_len {
        let is_wood_tap = rng_bub.next_unit() < 0.45;
        let base_freq = if is_wood_tap {
            240.0 + rng_bub.next_unit() * 340.0
        } else {
            750.0 + rng_bub.next_unit() * 1400.0
        };
        let dur = if is_wood_tap { 1100 } else { 1600 };
        let amp = 0.22 + 0.20 * rng_bub.next_unit();
        let mut phase = 0.0_f32;
        for k in 0..dur {
            let t = k as f32 / sr as f32;
            // バブルは周波数がふわっと上昇、ウッドタップは急速減衰
            let f = if is_wood_tap {
                base_freq * (-t * 18.0).exp().max(0.5)
            } else {
                base_freq * (1.0 + t * 14.0)
            };
            phase += 2.0 * PI * f / (sr as f32);
            let env = if is_wood_tap {
                (-t * 55.0).exp()
            } else {
                (t * 240.0).min(1.0) * (-t * 32.0).exp()
            };
            bubbles[idx + k] = (bubbles[idx + k] + phase.sin() * amp * env).clamp(-0.95, 0.95);
        }
        idx += 1800 + (rng_bub.next_unit() * 5200.0) as usize;
    }
    let bubbles_loop = make_seamless(bubbles, sr / 2);

    // 4. 🔔 ヒーリング・クリスタルベル (2.6秒ワンショット：3D定位確認にも最適)
    let chime_len = (sr as f32 * 2.6) as usize;
    let mut chime = Vec::with_capacity(chime_len);
    for n in 0..chime_len {
        let t = n as f32 / sr as f32;
        let attack = (t * 350.0).min(1.0);
        let h1 = (2.0 * PI * 528.0 * t).sin() * (-t * 1.9).exp() * 0.34;
        let h2 = (2.0 * PI * 1056.5 * t).sin() * (-t * 2.8).exp() * 0.18;
        let h3 = (2.0 * PI * 1589.0 * t).sin() * (-t * 3.9).exp() * 0.11;
        let h4 = (2.0 * PI * 2644.0 * t).sin() * (-t * 5.5).exp() * 0.07;
        chime.push(((h1 + h2 + h3 + h4) * attack).clamp(-0.95, 0.95));
    }

    vec![
        StoredClip {
            info: SfxClipInfo {
                id: "builtin:rain".to_string(),
                name: "🌧️ 窓辺のやさしい雨音".to_string(),
                category: "ambience".to_string(),
                duration_sec: rain_loop.len() as f32 / sr as f32,
                default_loop: true,
            },
            samples_48k_mono: Arc::from(rain_loop.into_boxed_slice()),
        },
        StoredClip {
            info: SfxClipInfo {
                id: "builtin:bonfire".to_string(),
                name: "🔥 焚き火・暖炉のパチパチ音".to_string(),
                category: "ambience".to_string(),
                duration_sec: fire_loop.len() as f32 / sr as f32,
                default_loop: true,
            },
            samples_48k_mono: Arc::from(fire_loop.into_boxed_slice()),
        },
        StoredClip {
            info: SfxClipInfo {
                id: "builtin:bubbles".to_string(),
                name: "🫧 耳元タッピング & 炭酸バブル".to_string(),
                category: "ambience".to_string(),
                duration_sec: bubbles_loop.len() as f32 / sr as f32,
                default_loop: true,
            },
            samples_48k_mono: Arc::from(bubbles_loop.into_boxed_slice()),
        },
        StoredClip {
            info: SfxClipInfo {
                id: "builtin:chime".to_string(),
                name: "🔔 ヒーリング・クリスタルベル".to_string(),
                category: "sfx".to_string(),
                duration_sec: chime.len() as f32 / sr as f32,
                default_loop: false,
            },
            samples_48k_mono: Arc::from(chime.into_boxed_slice()),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DspInitialConfig;

    #[test]
    fn test_builtin_clips_and_realtime_playback() {
        let params = Arc::new(SharedParams::from_config(&DspInitialConfig::default(), 60.0));
        let (ctrl, mut cons) = create_sfx_engine(PathBuf::from("nonexistent_sfx_test"), params);

        let list = ctrl.list_clips();
        assert!(list.len() >= 4, "内蔵ASMRプリセットが4種類以上生成されていること");

        ctrl.play(SfxSlotKind::Ambience, "builtin:rain", Some(true))
            .expect("should play builtin:rain");
        cons.poll_commands();

        let mut mono = vec![0.0_f32; 960];
        let (playing, peak) = cons.render_ambience(&mut mono);
        assert!(playing);
        assert!(peak > 0.001, "雨音波形が非ゼロで出力されること");
    }

    #[test]
    fn test_wav_bytes_decode_to_48k_mono() {
        // 最小の 16-bit 48kHz 1ch WAV バイト列をオンメモリ組み立てて Symphonia デコードを検証
        let num_samples = 480u32;
        let data_bytes = num_samples * 2;
        let mut wav = Vec::new();
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM = 1
        wav.extend_from_slice(&1u16.to_le_bytes()); // 1 ch
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&(48_000u32 * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for i in 0..num_samples {
            let s = (((i as f32) * 0.1).sin() * 16000.0) as i16;
            wav.extend_from_slice(&s.to_le_bytes());
        }

        let decoded = decode_audio_bytes_to_mono_48k(wav, Some("wav")).expect("WAV decode success");
        assert_eq!(decoded.len(), num_samples as usize);
        assert!(decoded.iter().any(|&v| v.abs() > 0.3));
    }
}
