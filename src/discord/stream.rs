use std::io::{Read, Result as IoResult, Seek, SeekFrom};
use std::sync::Arc;

use songbird::input::core::io::MediaSource;
use songbird::input::{Input, RawAdapter};

use crate::audio::capture::DISCORD_SAMPLE_RATE;
use crate::audio::hub::{AudioConsumerHub, FRAME_20MS_SAMPLES};

/// 20ms ステレオ f32LE フレームのバイトサイズ（960 frames × 2 ch × 4 bytes = 7,680 bytes）
pub const FRAME_20MS_BYTES: usize = FRAME_20MS_SAMPLES * std::mem::size_of::<f32>();

/// Songbird RawAdapter へ直結する低遅延・FFmpeg不使用のカスタム MediaSource
///
/// - `is_seekable() == false`, `byte_len() == None` により Symphonia の先読みシークを抑制
/// - `read()` 1回あたり最大 20ms（7,680 bytes）で即リターンし、内部バッファへの過剰蓄積を防止
pub struct LivePcmSource {
    hub: Arc<AudioConsumerHub>,
    session_gen: u64,
    sample_buf: Box<[f32; FRAME_20MS_SAMPLES]>,
    byte_buf: Box<[u8; FRAME_20MS_BYTES]>,
    byte_pos: usize,
    byte_len: usize,
}

impl LivePcmSource {
    pub fn new(hub: Arc<AudioConsumerHub>) -> Self {
        let session_gen = hub.activate_new_session();
        Self {
            hub,
            session_gen,
            sample_buf: Box::new([0.0_f32; FRAME_20MS_SAMPLES]),
            byte_buf: Box::new([0_u8; FRAME_20MS_BYTES]),
            byte_pos: 0,
            byte_len: 0,
        }
    }
}

impl Drop for LivePcmSource {
    fn drop(&mut self) {
        self.hub.deactivate_session(self.session_gen);
    }
}

impl Read for LivePcmSource {
    fn read(&mut self, out: &mut [u8]) -> IoResult<usize> {
        if out.is_empty() {
            return Ok(0);
        }

        // 新しい /join や /leave で世代が切り替わった場合は EOF を返して旧トラックを終了
        if !self.hub.is_session_current(self.session_gen) {
            return Ok(0);
        }

        // 前回生成した 20ms フレームの未送出端数が残っていれば先に返す
        if self.byte_pos < self.byte_len {
            let avail = self.byte_len - self.byte_pos;
            let to_copy = avail.min(out.len());
            out[..to_copy]
                .copy_from_slice(&self.byte_buf[self.byte_pos..self.byte_pos + to_copy]);
            self.byte_pos += to_copy;
            return Ok(to_copy);
        }

        // 新規 20ms フレーム（960 ステレオフレーム）をロックフリーハブから取得
        self.hub.pull_stereo_samples(&mut self.sample_buf[..]);

        // f32 Little-Endian バイト列へシリアライズ
        for (idx, &sample) in self.sample_buf.iter().enumerate() {
            let bytes = sample.to_le_bytes();
            let base = idx * 4;
            self.byte_buf[base..base + 4].copy_from_slice(&bytes);
        }

        self.byte_pos = 0;
        self.byte_len = FRAME_20MS_BYTES;

        // 1回の read() で最大 20ms 分（7,680 bytes）のみ返却して先読み遅延を防止
        let to_copy = FRAME_20MS_BYTES.min(out.len());
        out[..to_copy].copy_from_slice(&self.byte_buf[..to_copy]);
        self.byte_pos = to_copy;
        Ok(to_copy)
    }
}

impl Seek for LivePcmSource {
    fn seek(&mut self, _pos: SeekFrom) -> IoResult<u64> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "LivePcmSource はライブストリームのためシーク非対応です",
        ))
    }
}

impl MediaSource for LivePcmSource {
    fn is_seekable(&self) -> bool {
        false
    }

    fn byte_len(&self) -> Option<u64> {
        None
    }
}

/// 48kHz / 2ch ステレオの Songbird ライブ Input を生成する
pub fn create_live_songbird_input(hub: Arc<AudioConsumerHub>) -> Input {
    let source = LivePcmSource::new(hub);
    let raw_adapter = RawAdapter::new(source, DISCORD_SAMPLE_RATE, 2);
    Input::from(raw_adapter)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::hub::create_audio_hub;
    use crate::config::DspInitialConfig;
    use crate::dsp::params::SharedParams;

    #[test]
    fn test_live_pcm_source_caps_read_at_20ms_and_preserves_stereo_f32le() {
        let params = Arc::new(SharedParams::from_config(&DspInitialConfig::default(), 60.0));
        let (mut prod, hub) = create_audio_hub(params);
        let mut src = LivePcmSource::new(hub);

        // 40ms 分（2フレーム分）の既知パターンを投入
        let mut pattern = Vec::with_capacity(FRAME_20MS_SAMPLES * 2);
        for i in 0..(FRAME_20MS_SAMPLES / 2 * 2) {
            pattern.push((i as f32) * 0.0001); // L
            pattern.push(-(i as f32) * 0.0001); // R
        }
        prod.push_stereo(&pattern);

        // Symphonia の 32KB リードバッファを模擬して read() を呼ぶ
        let mut large_buf = vec![0_u8; 32_768];
        let n = src.read(&mut large_buf).expect("read should succeed");

        // 32KB 渡されても 20ms (7,680 bytes) で即リターンすること
        assert_eq!(n, FRAME_20MS_BYTES);
        assert!(!src.is_seekable());
        assert_eq!(src.byte_len(), None);

        // 先頭ステレオフレーム (i=1) の Little-Endian 復元検証
        let l1 = f32::from_le_bytes(large_buf[8..12].try_into().unwrap());
        let r1 = f32::from_le_bytes(large_buf[12..16].try_into().unwrap());
        assert!((l1 - 0.0001).abs() < 1e-7);
        assert!((r1 - (-0.0001)).abs() < 1e-7);
    }
}
