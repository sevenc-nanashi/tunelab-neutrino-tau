# Neutrino Tau for TuneLab

> [!WARNING]
> ボカコレに間に合わせるために突貫工事で作ったものなのでだいぶ雑だし動くことは保証できません。あくまで参考程度にしてください。

Neutrino Tau for TuneLab は [TuneLab](https://github.com/LiuYunPlayer/TuneLab) で Neutrino を使用するためのプラグインです。

## インストール

1. [Neutrino](https://studio-neutrino.com/) （**調声支援ツール同梱版**）の最新版をダウンロードしてインストールします。
2. [TuneLab](https://github.com/LiuYunPlayer/TuneLab) 2.1.0 以降をダウンロードしてインストールします。
3. [Releases](https://github.com/sevenc-nanashi/tunelab-neutrino-tau/releases) から最新の `tunelab-neutrino-tau-x.x.x.tlx` をダウンロードします。
4. `Extensions`から`Install/Update...`からダウンロードした `.tlx` ファイルを選択してインストールします。
5. TuneLab の `Settings` > `Extensions` > `Neutrino Tau` を開き、`NEUTRINO Path` の `...` ボタンから NEUTRINO のインストール先フォルダーを選択します。

## パートのプロパティ

### `styleShift`

- 型: number (integer)
- 既定値: `0`
- 範囲: `-24` 〜 `24` (半音)
- 小数で指定された場合は四捨五入されます。

`styleShift` は内部の推論時にノートを半音単位でシフトして音色傾向を変えるためのパラメータです。  
ピッチ推論に適用され、最終波形合成の基準キーにも反映されます。

### `waveformStyleShift`

- 型: number (integer)
- 既定値: `0`
- 範囲: `-24` 〜 `24` (半音)
- 小数で指定された場合は四捨五入されます。

`waveformStyleShift` は最終波形合成にのみ追加で適用される半音シフトです。  
`styleShift` に重ねて波形段でだけシフト量を調整できます。

### `pitchShiftCents`

- 型: number
- 既定値: `0`
- 範囲: `-2400` 〜 `2400` (cent)

`pitchShiftCents` は最終的な F0 にセント単位で適用されるピッチシフトです。  
`styleShift` / `waveformStyleShift` とは独立して、微細なキー調整に使えます。
