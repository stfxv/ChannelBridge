# Rust音声処理の検証範囲

音声処理とネイティブアダプタのテストは、物理入力や仮想マイクを開かずに実行できる。実際の機器を使う手順は[RUST_HAL_TEST.md](RUST_HAL_TEST.md)を参照する。

## 検証コマンド

リポジトリのルートで実行する。以下のコマンドはHALデバイスを開かない。

```sh
source scripts/rust-env.sh
cargo test --locked -p channelbridge-audio
bash scripts/test-rust.sh
```

`channelbridge-audio` のテストはDSPとキューの検査を行う。`scripts/test-rust.sh` はワークスペースのテストに加え、確保検査、並行モデル、releaseでの応答格子、ABI比較、CFPlugInの模擬HALを実行する。実際にロードされたドライバや物理入力の試験は含まない。

## 実装

- 通常は、仮想デバイスの時計を入力機器の時計に合わせ、サンプルを1ビットも変えずに渡す。経路と時計の制御は[ARCHITECTURE.md](ARCHITECTURE.md)にある。
- 時計を合わせられない古いドライバでは、自前の窓付きsinc補間で速度差を吸収する。フィルタの長さと形は `crates/audio/src/resample.rs` の `HALF_WIDTH`、`BETA`、`CUTOFF` が決める。係数表・作業履歴・FIFOは開始前に確保する。細かなクロック補正のたびに係数を作り直さない。
- サンプル位置は整数のカーソルと0〜1の小数位相に分け、大きな絶対位置の浮動小数加算を避ける。
- 機器のサンプル時刻と同じサンプルのホスト時刻から速度を推定する。コールバック到着時刻を機器の時計と混同しない。
- どちらの経路も、FIFOの充足量をゆっくり目標へ戻す。補正の上限は `MAXIMUM_OFFSET`、変化速度の上限は `MAXIMUM_SLEW` で、値の根拠は `crates/audio/src/drift.rs` のコメントにある。後段のサンプル位置を飛ばさない。
- 開始時は安全量を待つ。不足時は有効な出力の境界を `FADE_FRAMES` かけて処理し、欠けた範囲だけ無音にする。CoreAudioの経路は再作成しない。

方式の参照: Julius O. Smith著 [Windowed Sinc Interpolation](https://dsprelated.com/freebooks/pasp/Windowed_Sinc_Interpolation.html)。ChannelBridgeのコード・係数は新規実装で、既存リサンプラーの実装を取り込んでいない。

## 個別の検査

音声処理中のメモリ確保と解放は、DSPとネイティブアダプタで個別に検査する。リングとメーターの並行動作はLoomで検査する。

```sh
cargo run --locked -p channelbridge-audio --example realtime_allocations
cargo run --locked -p channelbridge-macos --example native_realtime_allocations
cargo test --locked -p channelbridge-audio --features model-check model_tests
```

入力機器から仮想マイクの録音までのビット一致と、時計がずれた時の途切れは、次のテストが調べる。後者は時計の誤差、パケット長、開始位相を総当たりする。

```sh
cargo test --locked -p channelbridge-macos --test listener_output
cargo test --locked --release -p channelbridge-audio --test steered_clock_matrix -- --include-ignored
```

補間フィルターの利得、位相成分、帯域外の減衰を調べるには、release構成で応答格子のテストを実行する。出力DSPの処理時間は `render_timing` で測定する。測定区間にはFIFOの読み出しと補間を含む。物理入力から通話相手までの遅延は実機で測定する。

```sh
cargo test --locked --release -p channelbridge-audio response_grid -- --ignored --nocapture
cargo run --locked --release -p channelbridge-audio --example render_timing
```
