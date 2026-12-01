# ASMD 今後のタスク・ロードマップ (Next Tasks)

Phase 1（Windows ビルド環境構築・TASCAM DR-07X 低遅延キャプチャ・バイノーラル DSP・ローカル試聴・Discord DAVE E2EE ステレオ配信・基本 Web ミキサー UI）は完了しています。
次回以降は以下の順序で動作確認および機能拡張を進めます。

---

## 0. Phase 1 実機動作確認・微調整（最優先）

- [ ] **ローカル試聴チェック (`loopback`)**
  - `.\target\release\asmd.exe loopback`（または `--output-device TASCAM`）を起動し、`http://127.0.0.1:8765` を開く
  - DR-07X の左右マイクをタップして L/R 分離と向きを確認し、必要に応じて「L/R 左右反転」や「Mid-Side ステレオ幅」の効きを確認する
- [ ] **Discord Bot 実機配信チェック (`run`)**
  - Discord Developer Portal で Bot を作成し、`.env` に `DISCORD_TOKEN` を設定してサーバーへ招待（`Connect`, `Speak`, `Use Application Commands`）
  - `.\target\release\asmd.exe run` を起動し、VC で `/join` を実行
  - 別アカウントまたはリスナー側でヘッドホン試聴し、以下を確認する：
    1. モノラル化されずバイノーラル定位（左右の耳元感）が維持されているか
    2. 発音から相手に届くまでの遅延が十分小さいか
    3. 10分以上連続配信しても遅延が蓄積しないか（ドリフト追従の動作確認）
- [ ] **実機フィードバックの反映**
  - 初期ゲイン値、ローカット周波数（初期値 40Hz）、リミッターの効き具合、バッファサイズの微調整

---

## 1. Phase 2：HRTF 360° 3D定位 ＆ マルチトラックミキシング（✅ 実装完了）

TASCAM の生バイノーラル音声に加えて、「別マイクの声」や「効果音・環境音」を頭の周囲 360° 好きな位置に配置・移動できるようにします。

- [x] **1-1. 3D 空間定位（HRTF）エンジンの実装 (`src/dsp/hrtf.rs`)**
  - `src/dsp/binaural.rs` に定義済みの `SpatialPos` / `Spatializer` トレイトを実装
  - 外部データ不要で即動作する **物理モデル型バイノーラルレンダラ (`PhysicalHrtfRenderer`)** を実装：
    - 両耳間時間差（ITD：分数サンプル遅延ライン補間）
    - 両耳間レベル差（ILD）＆ 近接効果 ＆ 反対側耳の頭部シャドウイング・前後ピンナフィルタ
    - 距離減衰（耳元 15cm の近接感 〜 数メートル離れた距離感）
  - 自動周回（Orbit LFO：音源が頭の周りを指定速度でゆっくり回転する機能）
- [x] **1-2. 別トーク用ボイスマイクトラックの追加 (`src/audio/voice.rs`, `src/audio/capture.rs`, `src/dsp/mixer.rs`)**
  - TASCAM DR-07X（ASMR 専用）とは別に、PC に接続したヘッドセット／トーク用マイクを同時キャプチャしてミックスする第2入力ストリーム機能（Web UI からの動的ホットスワップ対応）
  - トーク用 80Hz HPF & ヒステリシス付きノイズゲート、独立ゲイン・ミュート、3D 定位対応
- [x] **1-3. 効果音・環境音（SFX / Ambience）再生トラック (`src/audio/sfx.rs`)**
  - 内蔵 ASMR サウンドプリセット 4種（雨音・焚き火・タッピング&バブル・クリスタルベル）および WAV / OGG / MP3 / FLAC ファイルデコード対応（ブラウザからのドラッグ＆ドロップ追加対応）
  - 環境音ループスロット（Ambience）とワンショット／ループ効果音スロット（SFX）の独立 3D 空間再生
- [x] **1-4. Web ミキサー UI 拡張：360° レーダー操作盤 (`assets/index.html`, `src/web/server.rs`)**
  - 頭を上から見た 2D レーダーキャンバスを追加し、Voice / Ambience / SFX アイコンをドラッグしてリアルタイムに耳元・背後・左右へ移動できる UI
  - 距離・仰角・自動周回スピード・耳元ワンクリックプリセット操作コントロール追加

---

## 2. Phase 3：極限低遅延（ASIO）・高精度実測 HRIR・運用強化

- [ ] **2-1. TASCAM 公式 ASIO ドライバ直結対応 (`--features asio`)**
  - LLVM / Clang + Steinberg ASIO SDK 導入手順の整備
  - TASCAM DR シリーズ用 ASIO ドライバ経由での超低遅延キャプチャ対応と検証
- [ ] **2-2. 実測 HRIR スフィア畳み込み対応 (`--features hrtf-ir`)**
  - `hrtf` クレートを用いた IRCAM / KEMAR 実測 HRIR データ（`.bin`）読み込みに対応し、前後・上下の耳介反射特性をよりリアルに再現
- [ ] **2-3. プリセット保存・読込 & Discord コマンド連携**
  - Web UI 上で調整したパラメータや 3D 配置を名前付きプリセットとして `config.toml` / `presets/` に保存・ワンクリック切り替え
  - Discord スラッシュコマンド（`/preset`, `/mute` など）からのリモート操作対応
