use anyhow::{anyhow, bail, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use cpal::{BufferSize, SampleFormat, StreamConfig, SupportedBufferSize};

use crate::config::TASCAM_PRIORITY_KEYWORDS;

/// デバイス表示名をハードウェア識別子（例: DR-07X, Realtek）込みで安全に取得するヘルパー
pub fn device_display_name(device: &cpal::Device) -> String {
    match device.description() {
        Ok(desc) => {
            let base = desc.name().trim();
            let mut extras: Vec<&str> = Vec::new();

            for candidate in [desc.manufacturer(), desc.driver()]
                .into_iter()
                .flatten()
                .chain(desc.extended().iter().map(|s| s.as_str()))
            {
                let c = candidate.trim();
                if !c.is_empty()
                    && !base.eq_ignore_ascii_case(c)
                    && !base.contains(c)
                    && !extras.iter().any(|e| e.eq_ignore_ascii_case(c))
                {
                    extras.push(c);
                }
            }

            if extras.is_empty() {
                base.to_string()
            } else {
                format!("{} ({})", base, extras.join(" / "))
            }
        }
        Err(_) => "Unknown Audio Device".to_string(),
    }
}

/// デバイス名が TASCAM 製品に該当する場合、一致したキーワードを返す
pub fn match_tascam_keyword(name: &str) -> Option<&'static str> {
    let upper = name.to_ascii_uppercase();
    for &kw in TASCAM_PRIORITY_KEYWORDS {
        if upper.contains(&kw.to_ascii_uppercase()) {
            return Some(kw);
        }
    }
    None
}

/// 選択された入力ストリーム設定
#[derive(Debug, Clone)]
pub struct ChosenStreamConfig {
    pub config: StreamConfig,
    pub sample_format: SampleFormat,
    pub fixed_frames: Option<u32>,
}

/// CLI `asmd devices` 用：システム上のオーディオ入出力デバイス一覧を表示する
pub fn print_audio_devices() -> Result<()> {
    println!("============================================================");
    println!("  ASMD オーディオデバイス診断 (TASCAM DR-07X 対応チェック)");
    println!("============================================================");

    for host_id in cpal::available_hosts() {
        let host = match cpal::host_from_id(host_id) {
            Ok(h) => h,
            Err(e) => {
                println!("\n[Host: {:?}] 初期化スキップ ({e})", host_id);
                continue;
            }
        };

        println!("\n■ ホスト API: {:?}", host.id());

        let default_in_name = host
            .default_input_device()
            .map(|d| device_display_name(&d));
        let default_out_name = host
            .default_output_device()
            .map(|d| device_display_name(&d));

        println!("  [入力デバイス (マイク / オーディオI/F)]");
        match host.input_devices() {
            Ok(devices) => {
                let mut count = 0;
                for dev in devices {
                    count += 1;
                    let name = device_display_name(&dev);
                    let is_default = default_in_name.as_deref() == Some(name.as_str());
                    let tascam_tag = match_tascam_keyword(&name);

                    let badge = match (tascam_tag, is_default) {
                        (Some(kw), true) => format!(" ★ TASCAM ({kw}) / Windows既定"),
                        (Some(kw), false) => format!(" ★ TASCAM ({kw}) 推奨!"),
                        (None, true) => " [Windows既定]".to_string(),
                        (None, false) => String::new(),
                    };

                    println!("    {count}. {name}{badge}");

                    if let Ok(configs) = dev.supported_input_configs() {
                        let all_cfgs: Vec<_> = configs.collect();
                        if !all_cfgs.is_empty() {
                            let mut channels: Vec<u16> =
                                all_cfgs.iter().map(|c| c.channels()).collect();
                            channels.sort_unstable();
                            channels.dedup();

                            let supports_rate = |r: u32| {
                                all_cfgs
                                    .iter()
                                    .any(|c| r >= c.min_sample_rate() && r <= c.max_sample_rate())
                            };
                            let mut rate_badges = Vec::new();
                            if supports_rate(48_000) {
                                rate_badges.push("48kHz(最適✓)");
                            }
                            if supports_rate(44_100) {
                                rate_badges.push("44.1kHz");
                            }
                            if supports_rate(96_000) {
                                rate_badges.push("96kHz");
                            }

                            let mut fmts: Vec<String> = all_cfgs
                                .iter()
                                .map(|c| format!("{:?}", c.sample_format()))
                                .collect();
                            fmts.sort();
                            fmts.dedup();

                            let ch_str = channels
                                .iter()
                                .map(|c| format!("{c}ch"))
                                .collect::<Vec<_>>()
                                .join("/");
                            let rate_str = if rate_badges.is_empty() {
                                format!(
                                    "{}〜{} Hz",
                                    all_cfgs.iter().map(|c| c.min_sample_rate()).min().unwrap_or(0),
                                    all_cfgs.iter().map(|c| c.max_sample_rate()).max().unwrap_or(0)
                                )
                            } else {
                                rate_badges.join(", ")
                            };

                            println!(
                                "       └ 対応: {} | レート: {} | 形式: {}",
                                ch_str,
                                rate_str,
                                fmts.join("/")
                            );
                        }
                    }
                }
                if count == 0 {
                    println!("    (入力デバイスが見つかりません)");
                }
            }
            Err(e) => println!("    入力デバイスの列挙に失敗しました: {e}"),
        }

        println!("\n  [出力デバイス (ローカル試聴 loopback 用)]");
        match host.output_devices() {
            Ok(devices) => {
                let mut count = 0;
                for dev in devices {
                    count += 1;
                    let name = device_display_name(&dev);
                    let default_mark = if default_out_name.as_deref() == Some(name.as_str()) {
                        " [Windows既定]"
                    } else {
                        ""
                    };
                    println!("    {count}. {name}{default_mark}");
                }
                if count == 0 {
                    println!("    (出力デバイスが見つかりません)");
                }
            }
            Err(e) => println!("    出力デバイスの列挙に失敗しました: {e}"),
        }
    }

    println!("\n------------------------------------------------------------");
    println!("ヒント: TASCAM DR-07X を USB 接続し、本体画面で");
    println!("  [メニュー/USB] -> [オーディオI/F] -> [サンプル: 48kHz] -> [実行]");
    println!("を選択すると、リサンプリング遅延ゼロの最高音質で認識されます。");
    println!("============================================================");
    Ok(())
}

/// Web UI のドロップダウン表示用に入力デバイス名一覧を返す
pub fn list_input_device_names() -> Vec<String> {
    let host = cpal::default_host();
    let mut names = Vec::new();
    if let Ok(iter) = host.input_devices() {
        for d in iter {
            let name = device_display_name(&d);
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

/// 設定名（または TASCAM 自動検出）に基づき入力デバイスを選択する
pub fn select_input_device(
    host: &cpal::Host,
    requested_substring: &str,
) -> Result<(cpal::Device, String)> {
    let mut all_devices = Vec::new();
    if let Ok(iter) = host.input_devices() {
        for d in iter {
            let name = device_display_name(&d);
            all_devices.push((d, name));
        }
    }

    let trimmed = requested_substring.trim();
    if !trimmed.is_empty() {
        let needle = trimmed.to_ascii_lowercase();
        if let Some((dev, name)) = all_devices
            .into_iter()
            .find(|(_, name)| name.to_ascii_lowercase().contains(&needle))
        {
            return Ok((dev, name));
        }
        bail!(
            "指定された入力デバイス '{}' が見つかりません。`asmd devices` で接続名を確認してください。",
            trimmed
        );
    }

    // 未指定時は TASCAM (DR-07X 最優先) を自動探索
    for &kw in TASCAM_PRIORITY_KEYWORDS {
        let kw_upper = kw.to_ascii_uppercase();
        if let Some(idx) = all_devices
            .iter()
            .position(|(_, name)| name.to_ascii_uppercase().contains(&kw_upper))
        {
            let (dev, name) = all_devices.swap_remove(idx);
            tracing::info!("TASCAM 入力デバイスを自動検出しました ({kw}): {name}");
            return Ok((dev, name));
        }
    }

    // フォールバック：Windows 既定の入力デバイス
    if let Some(default_dev) = host.default_input_device() {
        let name = device_display_name(&default_dev);
        tracing::warn!(
            "TASCAM デバイスが見つからなかったため、既定の入力デバイスを使用します: {}",
            name
        );
        return Ok((default_dev, name));
    }

    if let Some((dev, name)) = all_devices.into_iter().next() {
        return Ok((dev, name));
    }

    Err(anyhow!(
        "利用可能なマイク／オーディオ入力デバイスが1つも見つかりません。DR-07X の USB オーディオI/F モードを確認してください。"
    ))
}

/// ローカル試聴用の出力デバイスを選択する
pub fn select_output_device(
    host: &cpal::Host,
    requested_substring: &str,
) -> Result<(cpal::Device, String)> {
    let trimmed = requested_substring.trim();
    if !trimmed.is_empty() {
        let needle = trimmed.to_ascii_lowercase();
        if let Ok(iter) = host.output_devices() {
            for d in iter {
                let name = device_display_name(&d);
                if name.to_ascii_lowercase().contains(&needle) {
                    return Ok((d, name));
                }
            }
        }
        bail!(
            "指定された出力デバイス '{}' が見つかりません。`asmd devices` で確認してください。",
            trimmed
        );
    }

    let dev = host
        .default_output_device()
        .ok_or_else(|| anyhow!("既定のオーディオ出力デバイス（ヘッドホン／スピーカー）が見つかりません。"))?;
    let name = device_display_name(&dev);
    Ok((dev, name))
}

/// バイノーラル収音に最適なステレオ・低遅延設定を選定する
pub fn choose_best_input_config(
    device: &cpal::Device,
    preferred_rate: u32,
    preferred_frames: u32,
) -> Result<ChosenStreamConfig> {
    let mut best_score = i32::MIN;
    let mut best_candidate: Option<(u16, u32, SampleFormat, Option<u32>)> = None;

    if let Ok(ranges) = device.supported_input_configs() {
        for range in ranges {
            let ch = range.channels();
            let min_r = range.min_sample_rate();
            let max_r = range.max_sample_rate();
            let fmt = range.sample_format();

            let chosen_rate = if preferred_rate >= min_r && preferred_rate <= max_r {
                preferred_rate
            } else if 48_000 >= min_r && 48_000 <= max_r {
                48_000
            } else if 44_100 >= min_r && 44_100 <= max_r {
                44_100
            } else {
                max_r
            };

            let mut score = 0i32;
            // ステレオ（2ch）最優先、次に多ch、最後に1ch
            score += match ch {
                2 => 1000,
                c if c > 2 => 800,
                1 => 200,
                _ => 0,
            };
            // 48kHz 一致を最優先
            if chosen_rate == preferred_rate {
                score += 500;
            } else if chosen_rate == 48_000 {
                score += 450;
            } else if chosen_rate == 44_100 {
                score += 300;
            }
            // サンプル形式スコア
            score += match fmt {
                SampleFormat::F32 => 100,
                SampleFormat::I32 => 80,
                SampleFormat::I16 => 60,
                SampleFormat::U16 => 40,
                _ => -500, // 未対応形式は除外
            };

            let fixed_frames = match range.buffer_size() {
                SupportedBufferSize::Range { min, max } => {
                    if preferred_frames == 0 {
                        None
                    } else {
                        Some(preferred_frames.clamp((*min).max(64), *max))
                    }
                }
                SupportedBufferSize::Unknown => None,
            };

            if score > best_score && score > 0 {
                best_score = score;
                best_candidate = Some((ch, chosen_rate, fmt, fixed_frames));
            }
        }
    }

    if let Some((channels, rate, sample_format, fixed_frames)) = best_candidate {
        let buffer_size = match fixed_frames {
            Some(f) => BufferSize::Fixed(f),
            None => BufferSize::Default,
        };
        return Ok(ChosenStreamConfig {
            config: StreamConfig {
                channels,
                sample_rate: rate,
                buffer_size,
            },
            sample_format,
            fixed_frames,
        });
    }

    // フォールバック：OS の default_input_config を使用
    let def = device
        .default_input_config()
        .map_err(|e| anyhow!("入力デバイスの標準フォーマット取得に失敗しました: {e}"))?;
    Ok(ChosenStreamConfig {
        config: def.clone().into(),
        sample_format: def.sample_format(),
        fixed_frames: None,
    })
}
