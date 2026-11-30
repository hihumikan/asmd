# ASMD — TASCAM DR-07X 対応 低遅延バイノーラル ASMR Discord Voice Bot

TASCAM DR-07X などのバイノーラル／ステレオマイク入力を、**モノラル化・ノイズ抑制による音質劣化なし**（48kHz / 2ch ステレオ / Opus / DAVE E2EE 対応）かつ**極低遅延**で Discord ボイスチャンネルへ届ける Windows ネイティブアプリケーションです。

---

## 1. TASCAM DR-07X の推奨接続設定（最小遅延・最高音質）

1. DR-07X を USB ケーブルで Windows PC に接続します。
2. DR-07X 本体の画面で **`オーディオI/F` (Audio I/F)** を選択して Enter を押します。
3. 以下の項目を合わせて **`実行` (Exec)** を選択します：
   - **接続先**: `PC/Mac`
   - **サンプル**: **`48kHz`**（※ Discord ネイティブの 48kHz に合わせるとリサンプリング遅延ゼロになります）
4. Windows の「設定 → システム → サウンド → サウンドの詳細設定 → **録音** タブ」で **DR-07X** のプロパティを開き、「詳細」タブが **`2チャンネル、16ビット(または24ビット)、48000 Hz (DVD の音質)`** になっていることを確認してください。
   - ※ DR-07X を繋いだ際、Windows の既定のスピーカー出力も DR-07X に切り替わることがあります。PC 側のヘッドホンで Discord を聴く場合は、Windows の出力デバイスを普段お使いのヘッドホンに戻しておいてください。

---

## 2. クイックスタート（3ステップ）

### Step 1: デバイス認識チェック
```powershell
.\target\release\asmd.exe devices
```
一覧に `★ TASCAM (DR-07X) 推奨!` と `2ch | 48000 Hz` が表示されれば準備完了です。

### Step 2: ローカル試聴モード（Discord 接続前のバイノーラル確認）
Discord Bot トークンを設定する前でも、手元のヘッドホンでバイノーラル感・L/R の向き・Web ミキサーの効きを即座にテストできます（※ハウリング防止のため必ずヘッドホンをご使用ください）：
```powershell
.\target\release\asmd.exe loopback
```
起動中にブラウザで **`http://127.0.0.1:8765`** を開くと、以下の調整がリアルタイムに行えます：
- **L/R 左右反転**: DR-07X の可動式マイク（A-B 外向き / X-Y 内向き交差）の向きと左右が逆の場合にワンクリック補正
- **Mid-Side ステレオ幅**: `0%`（モノラル）〜 `100%`（原音）〜 `200%`（耳元ワイド強調）
- **左右バランス / 入力ゲイン / ローカット HPF (空調ノイズ除去) / ゼロ遅延耳保護ピークリミッター**

### Step 3: Discord Bot で低遅延バイノーラル配信
1. [Discord Developer Portal](https://discord.com/developers/applications) で Application & Bot を作成し、Bot Token を取得します。
2. OAuth2 URL Generator で Scopes に `bot`, `applications.commands`、Bot Permissions に `Connect`, `Speak`, `Use Voice Activity` を付けて自分のサーバーへ招待します。
3. `.env.example` を `.env` にコピーし、取得したトークンを記載します：
   ```env
   DISCORD_TOKEN=ここにBotトークンを貼り付け
   ```
4. 起動します：
   ```powershell
   .\target\release\asmd.exe run
   ```
5. Discord のボイスチャンネルに入った状態で **`/join`** スラッシュコマンドを実行すると、即座に 48kHz ステレオ配信が始まります（終了時は **`/leave`**、状態確認は **`/status`**）。
   - ※ あなた自身の Discord 通話マイクはミュートにしておくと、モノラル音声との二重聴こえを防げます。
