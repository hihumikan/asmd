use std::f32::consts::PI;
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};
use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::audio::capture::DISCORD_SAMPLE_RATE;
use crate::audio::device::{choose_best_input_config, device_display_name};
use crate::dsp::params::{db_to_linear, SharedParams};
use crate::dsp::resampler::StereoResampler;

/// 第2ボイスマイク用のドリフト上限（ミリ秒：48kHz モノラルで 35ms = 1,680 サンプル）
const MAX_VOICE_BUFFER_SAMPLES: usize = 48 * 35;

/// トーク用マイクのノイズゲート & 80Hz 吹かれ防止ローカットフィルタ
pub struct VoiceNoiseGate {
    sample_rate: f32,
    // 80Hz 1次ハイパスフィルタ状態
    hpf_prev_in: f32,
    hpf_prev_out: f32,
    hpf_coeff: f32,
    // エンベロープ検出 & ゲートゲイン
    env_level: f32,
    env_attack_coeff: f32,
    env_release_coeff: f32,
    gate_gain: f32,
    gate_attack_coeff: f32,
    gate_release_coeff: f32,
    hold_samples_remaining: usize,
    hold_duration_samples: usize,
    is_open: bool,
}

impl VoiceNoiseGate {
    pub fn new(sample_rate: f32) -> Self {
        let sr = sample_rate.max(8_000.0);
        // 80Hz 1次HPF: R = exp(-2π * fc / sr)
        let hpf_coeff = (-2.0 * PI * 80.0 / sr).exp();
        let coeff_ms = |ms: f32| (-1.0 / (sr * ms * 0.001).max(1.0)).exp();

        Self {
            sample_rate: sr,
            hpf_prev_in: 0.0,
            hpf_prev_out: 0.0,
            hpf_coeff,
            env_level: 0.0,
            env_attack_coeff: coeff_ms(1.5),
            env_release_coeff: coeff_ms(45.0),
            gate_gain: 0.0,
            gate_attack_coeff: coeff_ms(2.5),
            gate_release_coeff: coeff_ms(110.0),
            hold_samples_remaining: 0,
            hold_duration_samples: (sr * 0.085) as usize, // 語尾切れを防ぐ 85ms ホールド
            is_open: false,
        }
    }

    #[allow(dead_code)]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    /// モノラルバッファへローカットHPFとヒステリシス付きノイズゲートをインプレース適用し、
    /// `(入力ピーク振幅, ゲート開放状態)` を返す
    pub fn process_in_place(
        &mut self,
        mono: &mut [f32],
        gate_enabled: bool,
        threshold_db: f32,
    ) -> (f32, bool) {
        let open_thresh = db_to_linear(threshold_db.clamp(-65.0, -10.0));
        // チャタリング防止のため閉じるしきい値は 4.5dB 低く設定
        let close_thresh = open_thresh * 0.60;
        let mut peak = 0.0_f32;

        for s in mono.iter_mut() {
            let raw = if s.is_finite() { *s } else { 0.0 };
            // 80Hz ローカット HPF
            let hpf_out = self.hpf_coeff * (self.hpf_prev_out + raw - self.hpf_prev_in);
            self.hpf_prev_in = raw;
            self.hpf_prev_out = if hpf_out.is_finite() { hpf_out } else { 0.0 };

            let abs_v = self.hpf_prev_out.abs();
            peak = peak.max(abs_v);

            if !gate_enabled {
                self.is_open = true;
                self.gate_gain = 1.0;
                *s = self.hpf_prev_out;
                continue;
            }

            // エンベロープ追従
            if abs_v > self.env_level {
                self.env_level = abs_v + self.env_attack_coeff * (self.env_level - abs_v);
            } else {
                self.env_level = abs_v + self.env_release_coeff * (self.env_level - abs_v);
            }

            // ヒステリシス + ホールド判定
            if self.env_level >= open_thresh {
                self.is_open = true;
                self.hold_samples_remaining = self.hold_duration_samples;
            } else if self.is_open {
                if self.hold_samples_remaining > 0 {
                    self.hold_samples_remaining -= 1;
                } else if self.env_level < close_thresh {
                    self.is_open = false;
                }
            }

            let target_gain = if self.is_open { 1.0 } else { 0.0 };
            if target_gain > self.gate_gain {
                self.gate_gain =
                    target_gain + self.gate_attack_coeff * (self.gate_gain - target_gain);
            } else {
                self.gate_gain =
                    target_gain + self.gate_release_coeff * (self.gate_gain - target_gain);
            }

            *s = self.hpf_prev_out * self.gate_gain;
        }

        (peak, self.is_open)
    }
}

/// メインオーディオスレッド（RealtimeMixer）側が独占所有するロックフリー受信用コンシューマ
pub struct VoiceMixerConsumer {
    cons: HeapCons<f32>,
    last_sample: f32,
}

impl VoiceMixerConsumer {
    /// 第2ボイスマイクから 48kHz モノラルサンプルをノンブロッキングで引き出す。
    /// 非同期クロック間のドリフト蓄積を自動で防止する。
    pub fn pull_mono_samples(&mut self, out: &mut [f32], active: bool) -> bool {
        if !active {
            let stale = self.cons.occupied_len();
            if stale > 0 {
                self.cons.skip(stale);
            }
            self.last_sample = 0.0;
            return false;
        }

        let needed = out.len();
        if needed == 0 {
            return false;
        }

        let occupied = self.cons.occupied_len();
        // クロック差でバッファが上限を超えた場合は最新付近へスキップして低遅延を維持
        if occupied > MAX_VOICE_BUFFER_SAMPLES && occupied > needed * 2 {
            let keep = (MAX_VOICE_BUFFER_SAMPLES / 2).max(needed);
            self.cons.skip(occupied - keep);
        }

        let avail = self.cons.occupied_len().min(needed);
        if avail > 0 {
            self.cons.pop_slice(&mut out[..avail]);
            self.last_sample = out[avail - 1];
        }

        // わずかなクロック不足時は急激なゼロ切断を避けて滑らかに減衰
        for s in &mut out[avail..] {
            self.last_sample *= 0.90;
            if self.last_sample.abs() < 1e-6 {
                self.last_sample = 0.0;
            }
            *s = self.last_sample;
        }

        avail > 0
    }
}

struct RunningVoiceWorker {
    stop_tx: mpsc::Sender<()>,
    handle: JoinHandle<()>,
}

/// 第2トーク用ボイスマイクの開始・動的切り替え・停止を管理するコントローラ
pub struct VoiceController {
    shared_prod: Arc<Mutex<HeapProd<f32>>>,
    worker: Mutex<Option<RunningVoiceWorker>>,
    params: Arc<SharedParams>,
    preferred_rate: u32,
    buffer_frames: u32,
}

/// 第2ボイスマイク用のロックフリー通信ペアを生成する
pub fn create_voice_channel(
    params: Arc<SharedParams>,
    preferred_rate: u32,
    buffer_frames: u32,
) -> (Arc<VoiceController>, VoiceMixerConsumer) {
    let rb = HeapRb::<f32>::new(DISCORD_SAMPLE_RATE as usize); // 1秒分の余裕容量
    let (prod, cons) = rb.split();

    let ctrl = Arc::new(VoiceController {
        shared_prod: Arc::new(Mutex::new(prod)),
        worker: Mutex::new(None),
        params,
        preferred_rate,
        buffer_frames,
    });

    let consumer = VoiceMixerConsumer {
        cons,
        last_sample: 0.0,
    };

    (ctrl, consumer)
}

impl VoiceController {
    /// 指定されたデバイス名（部分一致）で第2ボイスマイクを開始または切り替える。
    /// 空文字列 `""` が渡された場合は第2ボイスマイクを停止・無効化する。
    pub fn switch_device(&self, requested_device: &str) -> Result<Option<String>> {
        // まず既存のストリームがあれば安全に停止して Producer の競合を完全に無くす
        self.stop_current();

        let trimmed = requested_device.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }

        let (init_tx, init_rx) = mpsc::sync_channel::<Result<String>>(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();

        let query = trimmed.to_string();
        let prod_arc = Arc::clone(&self.shared_prod);
        let preferred_rate = self.preferred_rate;
        let buffer_frames = self.buffer_frames;

        let handle = thread::Builder::new()
            .name("asmd-voice-in".to_string())
            .spawn(move || {
                let host = cpal::default_host();
                let setup = (|| -> Result<(cpal::Stream, String)> {
                    let needle = query.to_ascii_lowercase();
                    let mut found = None;
                    if let Ok(iter) = host.input_devices() {
                        for d in iter {
                            let name = device_display_name(&d);
                            if name.to_ascii_lowercase().contains(&needle) {
                                found = Some((d, name));
                                break;
                            }
                        }
                    }

                    let Some((device, dev_name)) = found else {
                        bail!("指定されたトーク用マイク '{}' が見つかりません", query);
                    };

                    let chosen = choose_best_input_config(&device, preferred_rate, buffer_frames)?;
                    let in_rate = chosen.config.sample_rate;
                    let in_channels = chosen.config.channels as usize;

                    let stream = match build_voice_stream(
                        &device,
                        &chosen.config,
                        chosen.sample_format,
                        in_rate,
                        in_channels,
                        Arc::clone(&prod_arc),
                    ) {
                        Ok(s) => s,
                        Err(_) => {
                            let mut fb = chosen.config.clone();
                            fb.buffer_size = cpal::BufferSize::Default;
                            build_voice_stream(
                                &device,
                                &fb,
                                chosen.sample_format,
                                in_rate,
                                in_channels,
                                prod_arc,
                            )?
                        }
                    };

                    tracing::info!(
                        "第2ボイスマイク開始: '{}' ({} Hz, {}ch, {:?})",
                        dev_name,
                        in_rate,
                        in_channels,
                        chosen.sample_format
                    );
                    Ok((stream, dev_name))
                })();

                match setup {
                    Ok((stream, dev_name)) => {
                        if let Err(e) = stream.play() {
                            let _ = init_tx
                                .send(Err(anyhow!("トーク用マイクの開始に失敗しました: {e}")));
                            return;
                        }
                        let _ = init_tx.send(Ok(dev_name));
                        let _ = stop_rx.recv();
                        drop(stream);
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                    }
                }
            })?;

        match init_rx.recv() {
            Ok(Ok(active_name)) => {
                self.params
                    .set_voice_device_status(true, active_name.clone());
                if let Ok(mut guard) = self.worker.lock() {
                    *guard = Some(RunningVoiceWorker { stop_tx, handle });
                }
                Ok(Some(active_name))
            }
            Ok(Err(e)) => {
                let _ = handle.join();
                self.params.set_voice_device_status(false, String::new());
                Err(e)
            }
            Err(_) => {
                let _ = handle.join();
                self.params.set_voice_device_status(false, String::new());
                Err(anyhow!("トーク用マイクスレッドが異常終了しました"))
            }
        }
    }

    pub fn stop_current(&self) {
        self.params.set_voice_device_status(false, String::new());
        if let Ok(mut guard) = self.worker.lock() {
            if let Some(w) = guard.take() {
                let _ = w.stop_tx.send(());
                let _ = w.handle.join();
            }
        }
    }
}

impl Drop for VoiceController {
    fn drop(&mut self) {
        self.stop_current();
    }
}

struct VoiceCallbackState {
    in_channels: usize,
    stereo_tmp: Vec<f32>,
    resampled_48k: Vec<f32>,
    mono_out: Vec<f32>,
    resampler: StereoResampler,
    prod: Arc<Mutex<HeapProd<f32>>>,
}

impl VoiceCallbackState {
    fn new(in_rate: u32, in_channels: usize, prod: Arc<Mutex<HeapProd<f32>>>) -> Self {
        Self {
            in_channels: in_channels.max(1),
            stereo_tmp: Vec::with_capacity(2048 * 2),
            resampled_48k: Vec::with_capacity(2048 * 2),
            mono_out: Vec::with_capacity(2048),
            resampler: StereoResampler::new(in_rate, DISCORD_SAMPLE_RATE),
            prod,
        }
    }

    #[inline]
    fn on_samples<T, F>(&mut self, raw: &[T], mut to_f32: F)
    where
        T: Copy,
        F: FnMut(T) -> f32,
    {
        let ch = self.in_channels;
        let frames = raw.len() / ch;
        if frames == 0 {
            return;
        }

        self.stereo_tmp.clear();
        if ch == 1 {
            for &s in &raw[..frames] {
                let m = to_f32(s);
                self.stereo_tmp.push(m);
                self.stereo_tmp.push(m);
            }
        } else {
            // 2ch 以上のオーディオI/F（Ch1 のみにマイク接続等）でも確実に拾えるようモノラル合成
            for frame in raw.chunks_exact(ch) {
                let l = to_f32(frame[0]);
                let r = to_f32(frame[1]);
                let m = if r.abs() < 1e-5 {
                    l
                } else if l.abs() < 1e-5 {
                    r
                } else {
                    0.5 * (l + r)
                };
                self.stereo_tmp.push(m);
                self.stereo_tmp.push(m);
            }
        }

        self.resampler
            .process(&self.stereo_tmp, &mut self.resampled_48k);
        self.mono_out.clear();
        for pair in self.resampled_48k.chunks_exact(2) {
            self.mono_out.push(pair[0]);
        }

        // 稼働中のボイスワーカーは常に1スレッドのみのため try_lock は常時ノンブロッキング成功
        if let Ok(mut prod) = self.prod.try_lock() {
            let vacant = prod.vacant_len();
            let to_push = self.mono_out.len().min(vacant);
            if to_push > 0 {
                prod.push_slice(&self.mono_out[..to_push]);
            }
        }
    }
}

fn build_voice_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    format: SampleFormat,
    in_rate: u32,
    in_channels: usize,
    prod: Arc<Mutex<HeapProd<f32>>>,
) -> Result<cpal::Stream> {
    let err_fn = |err| {
        tracing::error!("第2ボイスマイク入力エラー: {err}");
    };
    let mut state = VoiceCallbackState::new(in_rate, in_channels, prod);

    let stream = match format {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _| state.on_samples(data, |s| s),
            err_fn,
            None,
        )?,
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _| state.on_samples(data, |s| s as f32 * (1.0 / 32768.0)),
            err_fn,
            None,
        )?,
        SampleFormat::I32 => device.build_input_stream(
            config,
            move |data: &[i32], _| state.on_samples(data, |s| s as f32 * (1.0 / 2_147_483_648.0)),
            err_fn,
            None,
        )?,
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _| {
                state.on_samples(data, |s| (s as f32 - 32768.0) * (1.0 / 32768.0))
            },
            err_fn,
            None,
        )?,
        other => bail!("未対応のボイスマイクフォーマットです: {:?}", other),
    };
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_noise_gate_suppresses_silence_and_opens_on_speech() {
        let mut gate = VoiceNoiseGate::new(48_000.0);

        // 1. -60dB 相当の微小フロアノイズはしきい値 (-40dB) 以下なのでゲートが閉じたまま抑制されること
        let mut quiet = vec![0.0008_f32; 960];
        for (i, s) in quiet.iter_mut().enumerate() {
            *s = ((i as f32) * 0.4).sin() * 0.0008;
        }
        let (_, open_quiet) = gate.process_in_place(&mut quiet, true, -40.0);
        assert!(!open_quiet);
        assert!(quiet.last().unwrap().abs() < 1e-4);

        // 2. -12dB 相当の音声信号で即座にゲートが開くこと
        let mut speech = vec![0.0_f32; 960];
        for (i, s) in speech.iter_mut().enumerate() {
            *s = ((i as f32) * 0.2).sin() * 0.25;
        }
        let (pk, open_speech) = gate.process_in_place(&mut speech, true, -40.0);
        assert!(open_speech);
        assert!(pk > 0.2);
        assert!(speech.last().unwrap().abs() > 0.05);
    }
}
