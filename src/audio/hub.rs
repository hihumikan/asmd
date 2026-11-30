use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ringbuf::traits::{Consumer, Observer, Producer, Split};
use ringbuf::{HeapCons, HeapProd, HeapRb};

use crate::dsp::params::SharedParams;

/// 48kHz ステレオ（2ch）の 1ミリ秒あたりサンプル数（48フレーム × 2ch = 96 f32）
pub const SAMPLES_PER_MS_48K_STEREO: f32 = 96.0;
/// Discord Opus 最小フレーム（20ms = 960フレーム × 2ch = 1,920 f32）
pub const FRAME_20MS_SAMPLES: usize = 960 * 2;
/// クロスフェード追従時のオーバーラップフレーム数（64フレーム ≒ 1.33ms）
const DRIFT_CROSSFADE_FRAMES: usize = 64;

/// オーディオスレッド（Producer）側が保持するロックフリー送出ハンドル
pub struct AudioHubProducer {
    prod: HeapProd<f32>,
    consumer_active: Arc<AtomicBool>,
}

impl AudioHubProducer {
    /// DSP 処理済みの 48kHz インターリーブステレオサンプルをロックフリーで書き込む
    #[inline]
    pub fn push_stereo(&mut self, samples: &[f32]) {
        if !self.consumer_active.load(Ordering::Relaxed) {
            return;
        }
        // フレーム境界（偶数サンプル単位）を維持して書き込む
        let vacant_even = self.prod.vacant_len() & !1;
        let to_write = samples.len().min(vacant_even) & !1;
        if to_write > 0 {
            self.prod.push_slice(&samples[..to_write]);
        }
    }
}

/// コンシューマ側（Songbird ストリームまたはローカル試聴出力）が共有するハブ
///
/// `/join` と `/leave` を何度繰り返しても安全に新しいストリームへ引き継げる世代管理を備えます。
pub struct AudioConsumerHub {
    cons: Mutex<HeapCons<f32>>,
    consumer_active: Arc<AtomicBool>,
    generation: AtomicU64,
    params: Arc<SharedParams>,
    last_sample_l: Mutex<f32>,
    last_sample_r: Mutex<f32>,
}

/// 500ms 分（48,000 サンプル = 24,000 ステレオフレーム）のリングバッファを生成
pub fn create_audio_hub(params: Arc<SharedParams>) -> (AudioHubProducer, Arc<AudioConsumerHub>) {
    let capacity = 48_000 * 2; // 1秒分（余裕を持たせつつ上限は max_buffer_ms で制御）
    let rb = HeapRb::<f32>::new(capacity);
    let (prod, cons) = rb.split();
    let consumer_active = Arc::new(AtomicBool::new(false));

    let producer = AudioHubProducer {
        prod,
        consumer_active: Arc::clone(&consumer_active),
    };

    let hub = Arc::new(AudioConsumerHub {
        cons: Mutex::new(cons),
        consumer_active,
        generation: AtomicU64::new(0),
        params,
        last_sample_l: Mutex::new(0.0),
        last_sample_r: Mutex::new(0.0),
    });

    (producer, hub)
}

impl AudioConsumerHub {
    /// 新しいコンシューマセッションを開始し、古い残留バッファをフラッシュして世代番号を返す
    pub fn activate_new_session(&self) -> u64 {
        let gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut cons) = self.cons.lock() {
            let stale = cons.occupied_len();
            if stale > 0 {
                cons.skip(stale);
            }
        }
        self.consumer_active.store(true, Ordering::Release);
        self.params.buffer_fill_ms.store(0.0);
        gen
    }

    /// 指定された世代が現在アクティブであればセッションを非アクティブ化する
    pub fn deactivate_session(&self, session_gen: u64) {
        if self.generation.load(Ordering::SeqCst) == session_gen {
            self.consumer_active.store(false, Ordering::Release);
            self.params.buffer_fill_ms.store(0.0);
        }
    }

    #[inline]
    pub fn is_session_current(&self, session_gen: u64) -> bool {
        self.generation.load(Ordering::Relaxed) == session_gen
            && self.consumer_active.load(Ordering::Relaxed)
    }

    #[allow(dead_code)]
    pub fn params(&self) -> &Arc<SharedParams> {
        &self.params
    }

    /// ドリフト防止（上限超過時のクロスフェード追従）とアンダーラン時の滑らかな減衰補完を行いつつ
    /// 指定されたインターリーブ f32 バッファ（偶数長）を満たす
    pub fn pull_stereo_samples(&self, out: &mut [f32]) {
        let needed = out.len() & !1;
        if needed == 0 {
            return;
        }

        let mut cons = match self.cons.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let occupied = cons.occupied_len() & !1;
        let max_ms = self.params.max_buffer_ms.load().clamp(25.0, 300.0);
        let max_samples = ((max_ms * SAMPLES_PER_MS_48K_STEREO) as usize) & !1;

        // --- ドリフト防止：蓄積量が max_samples を超えたら最新付近へクロスフェード追従 ---
        if occupied > max_samples && occupied > needed + DRIFT_CROSSFADE_FRAMES * 4 {
            // 目標水位は上限の半分（または最低 20ms フレーム + マージン）
            let target_keep = (max_samples / 2).max(needed + DRIFT_CROSSFADE_FRAMES * 2) & !1;
            if occupied > target_keep {
                let mut head_tail = [0.0_f32; DRIFT_CROSSFADE_FRAMES * 2];
                let xfade_samples = (DRIFT_CROSSFADE_FRAMES * 2).min(occupied - target_keep) & !1;
                let xfade_frames = xfade_samples / 2;

                // 破棄直前の波形先端を退避
                cons.pop_slice(&mut head_tail[..xfade_samples]);
                let remaining_to_drop = (occupied - target_keep - xfade_samples) & !1;
                if remaining_to_drop > 0 {
                    cons.skip(remaining_to_drop);
                }

                // 追従後の波形先端を取り出して線形クロスフェード合成し out の先頭へ配置
                let apply_samples = xfade_samples.min(needed);
                let mut post_skip = [0.0_f32; DRIFT_CROSSFADE_FRAMES * 2];
                cons.pop_slice(&mut post_skip[..apply_samples]);

                for i in 0..(apply_samples / 2) {
                    let alpha = (i + 1) as f32 / (xfade_frames.max(1) as f32);
                    out[i * 2] = head_tail[i * 2] * (1.0 - alpha) + post_skip[i * 2] * alpha;
                    out[i * 2 + 1] =
                        head_tail[i * 2 + 1] * (1.0 - alpha) + post_skip[i * 2 + 1] * alpha;
                }

                self.params.drift_trim_count.fetch_add(1, Ordering::Relaxed);

                // 残りの要求サンプルを読み出す
                let rest = &mut out[apply_samples..needed];
                let popped = cons.pop_slice(rest);
                self.fill_underrun_if_any(&mut rest[popped..]);
                self.update_last_and_metrics(&out[..needed], cons.occupied_len());
                return;
            }
        }

        // --- 通常読み出し ---
        let avail_even = (cons.occupied_len() & !1).min(needed);
        let popped = if avail_even > 0 {
            cons.pop_slice(&mut out[..avail_even])
        } else {
            0
        };

        if popped < needed {
            self.params.underrun_count.fetch_add(1, Ordering::Relaxed);
            self.fill_underrun_if_any(&mut out[popped..needed]);
        }

        self.update_last_and_metrics(&out[..needed], cons.occupied_len());
    }

    fn fill_underrun_if_any(&self, slice: &mut [f32]) {
        if slice.is_empty() {
            return;
        }
        let mut last_l = self.last_sample_l.lock().map(|g| *g).unwrap_or(0.0);
        let mut last_r = self.last_sample_r.lock().map(|g| *g).unwrap_or(0.0);
        // 急激なゼロ切断によるクリック音を防ぐ指数減衰フェードアウト
        for frame in slice.chunks_exact_mut(2) {
            last_l *= 0.92;
            last_r *= 0.92;
            if last_l.abs() < 1e-6 {
                last_l = 0.0;
            }
            if last_r.abs() < 1e-6 {
                last_r = 0.0;
            }
            frame[0] = last_l;
            frame[1] = last_r;
        }
    }

    fn update_last_and_metrics(&self, written: &[f32], remaining_samples: usize) {
        if written.len() >= 2 {
            if let Ok(mut l) = self.last_sample_l.lock() {
                *l = written[written.len() - 2];
            }
            if let Ok(mut r) = self.last_sample_r.lock() {
                *r = written[written.len() - 1];
            }
        }
        let fill_ms = remaining_samples as f32 / SAMPLES_PER_MS_48K_STEREO;
        self.params.buffer_fill_ms.store(fill_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DspInitialConfig;

    #[test]
    fn test_drift_prevention_trims_excess_latency() {
        let params = Arc::new(SharedParams::from_config(&DspInitialConfig::default(), 60.0));
        let (mut prod, hub) = create_audio_hub(Arc::clone(&params));
        let _gen = hub.activate_new_session();

        // 250ms 分（24,000 サンプル）を過剰に書き込む
        let excess_input = vec![0.25_f32; 24_000];
        prod.push_stereo(&excess_input);

        // 20ms フレームを 1 回読み出すだけで上限（60ms）以内に自動追従すること
        let mut out = vec![0.0_f32; FRAME_20MS_SAMPLES];
        hub.pull_stereo_samples(&mut out);

        let remaining_ms = params.buffer_fill_ms.load();
        assert!(
            remaining_ms <= 60.0,
            "ドリフト追従後のバッファ残量が上限を超えています: {remaining_ms} ms"
        );
        assert!(
            params.drift_trim_count.load(Ordering::Relaxed) >= 1,
            "ドリフト追従カウンタが加算されていること"
        );
    }
}
