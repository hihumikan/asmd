use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{BufferSize, SampleFormat, StreamConfig};

use crate::audio::device::{choose_best_input_config, select_input_device};
use crate::audio::hub::{create_audio_hub, AudioConsumerHub, AudioHubProducer};
use crate::audio::sfx::{create_sfx_engine, SfxController, SfxMixerConsumer};
use crate::audio::voice::{create_voice_channel, VoiceController, VoiceMixerConsumer};
use crate::config::AudioConfig;
use crate::dsp::mixer::RealtimeMixer;
use crate::dsp::params::{DeviceStatusInfo, SharedParams};
use crate::dsp::resampler::StereoResampler;

/// Discord 標準サンプルレート
pub const DISCORD_SAMPLE_RATE: u32 = 48_000;

/// 専用 OS スレッド上で cpal::Stream を保持・稼働させるキャプチャハンドル（Send + Sync 対応）
pub struct CaptureEngineHandle {
    stop_tx: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for CaptureEngineHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// メインキャプチャエンジンと補助 3D トラックコントローラ群のバンドル
pub struct CaptureSession {
    pub _guard: CaptureEngineHandle,
    pub hub: Arc<AudioConsumerHub>,
    pub voice_ctrl: Arc<VoiceController>,
    pub sfx_ctrl: Arc<SfxController>,
}

type InitPayload = (
    Arc<AudioConsumerHub>,
    Arc<VoiceController>,
    Arc<SfxController>,
);

/// 入力キャプチャ → サンプルレート変換(48kHz) → マルチトラック3Dミキサー → リングバッファ送出を開始する
pub fn start_capture_engine(
    audio_cfg: AudioConfig,
    mode_label: String,
    params: Arc<SharedParams>,
) -> Result<CaptureSession> {
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<InitPayload>>(1);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();
    let initial_voice_device = audio_cfg.voice_device.clone();

    let worker = thread::Builder::new()
        .name("asmd-capture".to_string())
        .spawn(move || {
            let host = cpal::default_host();
            let setup_result = (|| -> Result<(cpal::Stream, InitPayload)> {
                let (device, dev_name) = select_input_device(&host, &audio_cfg.input_device)?;
                let chosen = choose_best_input_config(
                    &device,
                    audio_cfg.preferred_sample_rate,
                    audio_cfg.buffer_frames,
                )?;

                let in_rate = chosen.config.sample_rate;
                let in_channels = chosen.config.channels as usize;

                if in_channels < 2 {
                    tracing::info!(
                        "モノラル(1ch)マイク '{}' を検出したため、自動的に「単一マイク 360° HRTF モード」を有効化しました（Web UI のレーダーで立体定位できます）",
                        dev_name
                    );
                }

                if in_rate != DISCORD_SAMPLE_RATE {
                    tracing::warn!(
                        "入力サンプルレートが {} Hz です（自動リサンプリングで 48000 Hz へ変換します）。DR-07X 本体および Windows 設定を 48000 Hz に合わせると最小遅延になります。",
                        in_rate
                    );
                } else {
                    tracing::info!(
                        "48000 Hz ネイティブ直通モードで動作します（リサンプリング遅延ゼロ）"
                    );
                }

                params.set_device_info(DeviceStatusInfo {
                    host_name: format!("{:?}", host.id()),
                    input_device_name: dev_name.clone(),
                    device_sample_rate: in_rate,
                    device_channels: chosen.config.channels,
                    buffer_frames: chosen.fixed_frames,
                    mode: mode_label.clone(),
                });

                let left_ch = audio_cfg.left_channel;
                let right_ch = audio_cfg.right_channel;
                let sfx_dir = PathBuf::from(&audio_cfg.sfx_dir);

                // 第1試行: 指定の低遅延固定バッファサイズ (Fixed) でオープン
                let (prod1, hub1) = create_audio_hub(Arc::clone(&params));
                let (voice_ctrl1, voice_cons1) = create_voice_channel(
                    Arc::clone(&params),
                    audio_cfg.preferred_sample_rate,
                    audio_cfg.buffer_frames,
                );
                let (sfx_ctrl1, sfx_cons1) =
                    create_sfx_engine(sfx_dir.clone(), Arc::clone(&params));

                match build_typed_input_stream(
                    &device,
                    &chosen.config,
                    chosen.sample_format,
                    in_rate,
                    in_channels,
                    left_ch,
                    right_ch,
                    Arc::clone(&params),
                    prod1,
                    voice_cons1,
                    sfx_cons1,
                ) {
                    Ok(stream) => {
                        tracing::info!(
                            "キャプチャ開始: '{}' ({} Hz, {}ch, {:?}, buffer={:?})",
                            dev_name,
                            in_rate,
                            in_channels,
                            chosen.sample_format,
                            chosen.config.buffer_size
                        );
                        Ok((stream, (hub1, voice_ctrl1, sfx_ctrl1)))
                    }
                    Err(first_err) => {
                        // 第2試行: ドライバが Fixed を拒否した場合は OS 標準バッファ (Default) へ自動フォールバック
                        tracing::warn!(
                            "固定バッファサイズでのオープンに失敗したため OS 標準バッファへ自動フォールバックします ({first_err})"
                        );
                        let mut fallback_cfg = chosen.config.clone();
                        fallback_cfg.buffer_size = BufferSize::Default;
                        let (prod2, hub2) = create_audio_hub(Arc::clone(&params));
                        let (voice_ctrl2, voice_cons2) = create_voice_channel(
                            Arc::clone(&params),
                            audio_cfg.preferred_sample_rate,
                            audio_cfg.buffer_frames,
                        );
                        let (sfx_ctrl2, sfx_cons2) =
                            create_sfx_engine(sfx_dir, Arc::clone(&params));

                        let stream = build_typed_input_stream(
                            &device,
                            &fallback_cfg,
                            chosen.sample_format,
                            in_rate,
                            in_channels,
                            left_ch,
                            right_ch,
                            Arc::clone(&params),
                            prod2,
                            voice_cons2,
                            sfx_cons2,
                        )?;
                        params.set_device_info(DeviceStatusInfo {
                            host_name: format!("{:?}", host.id()),
                            input_device_name: dev_name.clone(),
                            device_sample_rate: in_rate,
                            device_channels: chosen.config.channels,
                            buffer_frames: None,
                            mode: mode_label,
                        });
                        tracing::info!(
                            "キャプチャ開始 (OS標準バッファ): '{}' ({} Hz, {}ch, {:?})",
                            dev_name,
                            in_rate,
                            in_channels,
                            chosen.sample_format
                        );
                        Ok((stream, (hub2, voice_ctrl2, sfx_ctrl2)))
                    }
                }
            })();

            match setup_result {
                Ok((stream, payload)) => {
                    if let Err(e) = stream.play() {
                        let _ =
                            init_tx.send(Err(anyhow!("入力ストリームの開始に失敗しました: {e}")));
                        return;
                    }
                    let _ = init_tx.send(Ok(payload));
                    // 停止シグナルが来るまでストリームをこの OS スレッド上で維持
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                }
            }
        })?;

    match init_rx.recv() {
        Ok(Ok((hub, voice_ctrl, sfx_ctrl))) => {
            if !initial_voice_device.trim().is_empty() {
                if let Err(e) = voice_ctrl.switch_device(&initial_voice_device) {
                    tracing::warn!(
                        "初期トーク用マイク '{}' の自動接続をスキップしました: {}（Web UI からいつでも再選択できます）",
                        initial_voice_device,
                        e
                    );
                }
            }
            Ok(CaptureSession {
                _guard: CaptureEngineHandle {
                    stop_tx: Some(stop_tx),
                    worker: Some(worker),
                },
                hub,
                voice_ctrl,
                sfx_ctrl,
            })
        }
        Ok(Err(e)) => {
            let _ = worker.join();
            Err(e)
        }
        Err(_) => {
            let _ = worker.join();
            Err(anyhow!("キャプチャスレッドが初期化完了前に終了しました"))
        }
    }
}

/// コールバック内でヒープ再確保を行わないリアルタイム処理コンテキスト
struct CallbackPipeline {
    in_channels: usize,
    left_ch: usize,
    right_ch: usize,
    extracted_stereo: Vec<f32>,
    resampled_48k: Vec<f32>,
    resampler: StereoResampler,
    mixer: RealtimeMixer,
    producer: AudioHubProducer,
}

impl CallbackPipeline {
    fn new(
        in_rate: u32,
        in_channels: usize,
        left_ch: usize,
        right_ch: usize,
        params: Arc<SharedParams>,
        producer: AudioHubProducer,
        voice_cons: VoiceMixerConsumer,
        sfx_cons: SfxMixerConsumer,
    ) -> Self {
        Self {
            in_channels: in_channels.max(1),
            left_ch,
            right_ch,
            extracted_stereo: Vec::with_capacity(4096 * 2),
            resampled_48k: Vec::with_capacity(4096 * 2),
            resampler: StereoResampler::new(in_rate, DISCORD_SAMPLE_RATE),
            mixer: RealtimeMixer::new_with_aux(
                DISCORD_SAMPLE_RATE as f32,
                params,
                Some(voice_cons),
                Some(sfx_cons),
            ),
            producer,
        }
    }

    #[inline]
    fn process_frames<T, F>(&mut self, raw: &[T], mut to_f32: F)
    where
        T: Copy,
        F: FnMut(T) -> f32,
    {
        let ch = self.in_channels;
        let frames = raw.len() / ch;
        if frames == 0 {
            return;
        }

        self.extracted_stereo.clear();
        if self.extracted_stereo.capacity() < frames * 2 {
            self.extracted_stereo.reserve(frames * 2);
        }

        if ch == 1 {
            for &s in &raw[..frames] {
                let v = to_f32(s);
                self.extracted_stereo.push(v);
                self.extracted_stereo.push(v);
            }
        } else {
            let l_idx = self.left_ch.min(ch - 1);
            let r_idx = self.right_ch.min(ch - 1);
            for frame in raw.chunks_exact(ch) {
                self.extracted_stereo.push(to_f32(frame[l_idx]));
                self.extracted_stereo.push(to_f32(frame[r_idx]));
            }
        }

        self.resampler
            .process(&self.extracted_stereo, &mut self.resampled_48k);
        self.mixer.process_block(&mut self.resampled_48k);
        self.producer.push_stereo(&self.resampled_48k);
    }
}

#[allow(clippy::too_many_arguments)]
fn build_typed_input_stream(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_format: SampleFormat,
    in_rate: u32,
    in_channels: usize,
    left_ch: usize,
    right_ch: usize,
    params: Arc<SharedParams>,
    producer: AudioHubProducer,
    voice_cons: VoiceMixerConsumer,
    sfx_cons: SfxMixerConsumer,
) -> Result<cpal::Stream> {
    let err_fn = |err| {
        tracing::error!("オーディオ入力ストリームエラー: {err}");
    };

    let mut pipeline = CallbackPipeline::new(
        in_rate,
        in_channels,
        left_ch,
        right_ch,
        params,
        producer,
        voice_cons,
        sfx_cons,
    );

    let stream = match sample_format {
        SampleFormat::F32 => device.build_input_stream(
            config,
            move |data: &[f32], _| {
                pipeline.process_frames(data, |s| s);
            },
            err_fn,
            None,
        )?,
        SampleFormat::I16 => device.build_input_stream(
            config,
            move |data: &[i16], _| {
                pipeline.process_frames(data, |s| s as f32 * (1.0 / 32768.0));
            },
            err_fn,
            None,
        )?,
        SampleFormat::I32 => device.build_input_stream(
            config,
            move |data: &[i32], _| {
                pipeline.process_frames(data, |s| s as f32 * (1.0 / 2_147_483_648.0));
            },
            err_fn,
            None,
        )?,
        SampleFormat::U16 => device.build_input_stream(
            config,
            move |data: &[u16], _| {
                pipeline.process_frames(data, |s| (s as f32 - 32768.0) * (1.0 / 32768.0));
            },
            err_fn,
            None,
        )?,
        other => {
            return Err(anyhow!("未対応の入力サンプルフォーマットです: {:?}", other));
        }
    };

    Ok(stream)
}
