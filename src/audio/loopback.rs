use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, StreamTrait};
use cpal::{SampleFormat, StreamConfig};

use crate::audio::capture::DISCORD_SAMPLE_RATE;
use crate::audio::device::select_output_device;
use crate::audio::hub::AudioConsumerHub;
use crate::dsp::resampler::StereoResampler;

/// ローカルヘッドホン試聴（`asmd loopback`）用の出力エンジンハンドル
pub struct LoopbackOutputHandle {
    stop_tx: Option<mpsc::Sender<()>>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for LoopbackOutputHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.stop_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

/// AudioConsumerHub から 48kHz ステレオ音声を引き出し、ローカルヘッドホン出力へ低遅延再生する
pub fn start_loopback_output(
    requested_output_device: String,
    hub: Arc<AudioConsumerHub>,
) -> Result<LoopbackOutputHandle> {
    let (init_tx, init_rx) = mpsc::sync_channel::<Result<()>>(1);
    let (stop_tx, stop_rx) = mpsc::channel::<()>();

    let worker = thread::Builder::new()
        .name("asmd-loopback-out".to_string())
        .spawn(move || {
            let host = cpal::default_host();
            let setup_result = (|| -> Result<(cpal::Stream, u64)> {
                let (out_dev, out_name) = select_output_device(&host, &requested_output_device)?;
                let def_cfg = out_dev
                    .default_output_config()
                    .map_err(|e| anyhow!("出力デバイスの標準設定取得に失敗しました: {e}"))?;

                let out_format = def_cfg.sample_format();
                let out_cfg: StreamConfig = def_cfg.into();
                let out_rate = out_cfg.sample_rate;
                let out_channels = out_cfg.channels as usize;

                let session_gen = hub.activate_new_session();
                let hub_for_cb = Arc::clone(&hub);

                // 出力デバイスが 48kHz 以外（例: 44.1kHz や 96kHz）の場合も自動変換して試聴可能にする
                let mut out_resampler = StereoResampler::new(DISCORD_SAMPLE_RATE, out_rate);
                let mut pull_buf_48k: Vec<f32> = Vec::with_capacity(4096 * 2);
                let mut resampled_out: Vec<f32> = Vec::with_capacity(4096 * 2);

                let err_fn = |err| {
                    tracing::error!("ローカル出力ストリームエラー: {err}");
                };

                let stream = match out_format {
                    SampleFormat::F32 => out_dev.build_output_stream(
                        &out_cfg,
                        move |data: &mut [f32], _| {
                            render_loopback_frames(
                                &hub_for_cb,
                                &mut out_resampler,
                                out_rate,
                                out_channels,
                                &mut pull_buf_48k,
                                &mut resampled_out,
                                data,
                                |s| s,
                            );
                        },
                        err_fn,
                        None,
                    )?,
                    SampleFormat::I16 => out_dev.build_output_stream(
                        &out_cfg,
                        move |data: &mut [i16], _| {
                            render_loopback_frames(
                                &hub_for_cb,
                                &mut out_resampler,
                                out_rate,
                                out_channels,
                                &mut pull_buf_48k,
                                &mut resampled_out,
                                data,
                                |s| (s.clamp(-1.0, 1.0) * 32767.0) as i16,
                            );
                        },
                        err_fn,
                        None,
                    )?,
                    other => {
                        hub.deactivate_session(session_gen);
                        return Err(anyhow!("未対応の出力サンプルフォーマットです: {:?}", other));
                    }
                };

                tracing::info!(
                    "ローカル試聴出力を開始: '{}' ({} Hz, {}ch, {:?})",
                    out_name,
                    out_rate,
                    out_channels,
                    out_format
                );
                Ok((stream, session_gen))
            })();

            match setup_result {
                Ok((stream, session_gen)) => {
                    if let Err(e) = stream.play() {
                        hub.deactivate_session(session_gen);
                        let _ =
                            init_tx.send(Err(anyhow!("出力ストリームの再生開始に失敗しました: {e}")));
                        return;
                    }
                    let _ = init_tx.send(Ok(()));
                    let _ = stop_rx.recv();
                    hub.deactivate_session(session_gen);
                    drop(stream);
                }
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                }
            }
        })?;

    match init_rx.recv() {
        Ok(Ok(())) => Ok(LoopbackOutputHandle {
            stop_tx: Some(stop_tx),
            worker: Some(worker),
        }),
        Ok(Err(e)) => {
            let _ = worker.join();
            Err(e)
        }
        Err(_) => {
            let _ = worker.join();
            Err(anyhow!("ローカル出力スレッドが初期化完了前に終了しました"))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn render_loopback_frames<T, F>(
    hub: &AudioConsumerHub,
    resampler: &mut StereoResampler,
    out_rate: u32,
    out_channels: usize,
    pull_buf_48k: &mut Vec<f32>,
    resampled_out: &mut Vec<f32>,
    out_data: &mut [T],
    mut from_f32: F,
) where
    T: Copy,
    F: FnMut(f32) -> T,
{
    let ch = out_channels.max(1);
    let out_frames = out_data.len() / ch;
    if out_frames == 0 {
        return;
    }

    if out_rate == DISCORD_SAMPLE_RATE {
        pull_buf_48k.resize(out_frames * 2, 0.0);
        hub.pull_stereo_samples(pull_buf_48k);
        write_interleaved_to_output(pull_buf_48k, ch, out_data, &mut from_f32);
    } else {
        let in_frames = ((out_frames as f64 * DISCORD_SAMPLE_RATE as f64 / out_rate as f64).round()
            as usize)
            .max(1);
        pull_buf_48k.resize(in_frames * 2, 0.0);
        hub.pull_stereo_samples(pull_buf_48k);
        resampler.process(pull_buf_48k, resampled_out);
        write_interleaved_to_output(resampled_out, ch, out_data, &mut from_f32);
    }
}

fn write_interleaved_to_output<T, F>(
    stereo_src: &[f32],
    out_channels: usize,
    out_data: &mut [T],
    from_f32: &mut F,
) where
    T: Copy,
    F: FnMut(f32) -> T,
{
    let zero = from_f32(0.0);
    for (frame_idx, out_frame) in out_data.chunks_exact_mut(out_channels).enumerate() {
        let src_idx = frame_idx * 2;
        let (l, r) = if src_idx + 1 < stereo_src.len() {
            (stereo_src[src_idx], stereo_src[src_idx + 1])
        } else {
            (0.0, 0.0)
        };

        if out_channels == 1 {
            out_frame[0] = from_f32(0.5 * (l + r));
        } else {
            out_frame[0] = from_f32(l);
            out_frame[1] = from_f32(r);
            for extra in &mut out_frame[2..] {
                *extra = zero;
            }
        }
    }
}
