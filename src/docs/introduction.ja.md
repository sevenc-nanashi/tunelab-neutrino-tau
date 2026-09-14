# Neutrino Tau for TuneLab

[Neutrino Tau](https://studio-neutrino.com/)をTuneLabで使えるようにするための拡張機能。

## インストール

**調声支援ツール同梱版のNeutrinoが必要です。**
Neutrinoのパッケージをダウンロードして展開し、モデルをインストールした後、
拡張機能の設定でNeutrinoがインストールされているパスを「NEUTRINO Path」に設定してください。
例えば、`neutrino.exe` が `E:/tools/neutrino/bin/neutrino.exe` にある場合、"NEUTRINO Path" は `E:/tools/neutrino` になります。

## 立ち絵設定

`Settings` > `Extensions` > `Neutrino Tau` の `Singer backgrounds (restart required)` からキャラクターの立ち絵を設定できます。
`+`ボタンを押したあと、`Singer (model folder name)` には NEUTRINO の `model` フォルダー内の歌手フォルダー名を入力し、`Background image` から画像を選択してください。
例えば琴葉葵（`AOI`）の背景画像を設定する場合は、`Singer` に `AOI` を入力し、`Background image` に画像を設定します。
画像欄を空にするか項目を削除すると、そのキャラクターの背景設定を解除できます。変更は TuneLab の再起動後に反映されます。

## 長音について

`-`または`ー`は長音として扱われます。
長音は以下のように処理されます：

- ピッチはその伸ばされている母音として生成されます。つまり`さ` `ー`は`さ` `あ`として生成されます。
- 以降の生成は一つ前の母音が伸ばされたものとして扱われます。つまり`さ` `ー`は一つの長い `さ` として生成されます。

## パートのプロパティ

### `styleShift`

- 型: number (integer)
- 既定値: `0`
- 範囲: `-24` 〜 `24` (半音)

`styleShift` は内部の推論時にノートを半音単位でシフトして音色傾向を変えるためのパラメータです。  
例えば`12`に設定されていた場合、`C4`のノートは`C5`としてピッチが推論されます。
最後の波形合成は`C4`を基準に行われます。（単純なピッチシフトでの補正）

### `waveformStyleShift`

- 型: number (integer)
- 既定値: `0`
- 範囲: `-24` 〜 `24` (半音)

`waveformStyleShift` は最終波形合成にのみ追加で適用される半音シフトです。  
`styleShift` に重ねて波形段でだけシフト量を調整できます。

### `pitchShiftCents`

- 型: number
- 既定値: `0`
- 範囲: `-2400` 〜 `2400` (cent)

`pitchShiftCents` は最終的な F0 にセント単位で適用されるピッチシフトです。  
`styleShift` / `waveformStyleShift` とは独立して、微細なキー調整に使えます。
