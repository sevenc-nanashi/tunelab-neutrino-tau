# Neutrino Tau for TuneLab

TuneLab Extension for [Neutrino Tau](https://studio-neutrino.com/).

## Installation

**You need the version of Neutrino that includes "調声支援ツール同梱版" ("with tuning support tool") to use this extension.**  
After downloading and extracting the Neutrino package, and installing models to use, set "NEUTRINO Path" in the extension settings to the path where Neutrino is installed.  
For example, if your `neutrino.exe` is located at `E:/tools/neutrino/bin/neutrino.exe`, set "NEUTRINO Path" to `E:/tools/neutrino`.

## Singer Backgrounds

In `Settings` > `Extensions` > `Neutrino Tau`, press `+` under `Singer backgrounds (restart required)` to add a singer.
Enter the singer's folder name from NEUTRINO's `model` directory in `Singer (model folder name)` and select a `Background image`.
Use the folder name, which may differ from the singer's display name. Clear the image field or remove the entry to unset the background.
Restart TuneLab to apply the images to the piano roll.

## Long Notes

`-` or `ー` are treated as long notes.
Long notes are processed as follows:

- The pitch is generated as the vowel that is being extended. For example, `さ` `ー` is generated as `さ` `あ`.
- Subsequent generation is treated as the previous vowel being extended. For example, `さ` `ー` is treated as one long `さ`.

## Part Properties

### `styleShift`

- Type: number (integer)
- Default: `0`
- Range: `-24` to `24` (semitones)

`styleShift` is a parameter that shifts the notes in semitone units during internal inference to change the timbre tendency.
For example, if this value is set to `12` and the note is `C4`, the pitch inference will be performed as if the note is `C5`,
but the final waveform synthesis will still be based on `C4`. (with simply shifting the pitch)

### `waveformStyleShift`

- Type: number (integer)
- Default: `0`
- Range: `-24` to `24` (semitones)

`waveformStyleShift` is an additional semitone shift that is applied only to the score used for final waveform synthesis.

### `pitchShiftCents`

- Type: number
- Default: `0`
- Range: `-2400` to `2400` (cents)

`pitchShiftCents` is a pitch shift in cents that is applied to the final F0.
This value is independent of `styleShift` and `waveformStyleShift`, and is applied to the final F0 for fine-tuning the pitch.
