use itertools::Itertools;
use log::{debug, error, info};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[derive(Debug)]
pub struct Engine {
    dll_path: PathBuf,
    neutrino_path: std::path::PathBuf,
    preserve_synthesis_files: bool,
    server: Option<std::process::Child>,
}

type WavData = (wav_io::header::WavHeader, Vec<f32>);
const CLIENT_POLL_INTERVAL: Duration = Duration::from_millis(100);
const CANCEL_GRACE_PERIOD: Duration = Duration::from_secs(3);
const SERVER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const LOG_FILE_NAME: &str = "neutrino-tau-native.log";
static LOGGER_INIT: std::sync::Once = std::sync::Once::new();

const NEUTRINO_FILENAME: &str = cfg_select! {
    windows => "neutrino.exe",
    _ => "neutrino",
};
const NEUTRINO_SERVER_FILENAME: &str = cfg_select! {
    windows => "neutrino_server.exe",
    _ => "neutrino_server",
};
const NEUTRINO_CLIENT_FILENAME: &str = cfg_select! {
    windows => "neutrino_client.exe",
    _ => "neutrino_client",
};

impl Engine {
    pub fn new(
        dll_path: std::path::PathBuf,
        neutrino_path: std::path::PathBuf,
        preserve_synthesis_files: bool,
    ) -> anyhow::Result<Self> {
        init_logger(&dll_path);
        info!("Creating engine. dll_dir={}", dll_path.display());
        if !neutrino_path.exists() {
            error!("Neutrino path does not exist: {}", neutrino_path.display());
            return Err(anyhow::anyhow!(
                "Neutrino path does not exist: {}",
                neutrino_path.display()
            ));
        }
        let neutrino_executable = neutrino_path.join("bin").join(NEUTRINO_FILENAME);
        if !neutrino_executable.exists() {
            error!(
                "NEUTRINO executable does not exist: {}",
                neutrino_executable.display()
            );
            return Err(anyhow::anyhow!(
                "NEUTRINO executable does not exist: {}",
                neutrino_executable.display()
            ));
        }
        info!("Using neutrino_path={}", neutrino_path.display());

        Ok(Self {
            dll_path,
            neutrino_path,
            preserve_synthesis_files,
            server: None,
        })
    }

    fn spawn_server(&mut self) -> anyhow::Result<()> {
        if self
            .server
            .as_mut()
            .is_some_and(|s| s.try_wait().map(|w| w.is_none()).unwrap_or(false))
        {
            info!("Neutrino server is already running");
            return Ok(());
        }
        let server_path = self
            .neutrino_path
            .join("bin")
            .join(NEUTRINO_SERVER_FILENAME);
        if !server_path.exists() {
            error!(
                "Neutrino server executable not found at: {}",
                server_path.display()
            );
            return Err(anyhow::anyhow!(
                "Neutrino server executable not found at: {}",
                server_path.display()
            ));
        }
        info!("Spawning Neutrino server: {}", server_path.display());

        let child = std::process::Command::new(server_path)
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .spawn()
            .inspect_err(|e| {
                error!("Failed to spawn Neutrino server: {}", e);
            })
            .map_err(|e| anyhow::anyhow!("Failed to spawn Neutrino server: {}", e))?;

        self.server = Some(child);
        info!("Neutrino server spawned successfully");
        Ok(())
    }

    pub fn load_voices(&self) -> anyhow::Result<Vec<crate::speaker::VoiceSource>> {
        info!("Loading voice sources");
        let mut speakers = Vec::new();
        let models_path = self.neutrino_path.join("model");
        if !models_path.exists() {
            error!("Neutrino model directory not found");
            return Err(anyhow::anyhow!("Neutrino model directory not found"));
        }

        for entry in std::fs::read_dir(models_path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                match crate::speaker::VoiceSource::load(&entry.path()) {
                    Ok(voice) => speakers.push(voice),
                    Err(e) => {
                        error!(
                            "Failed to load voice from {}: {}",
                            entry.path().display(),
                            e
                        );
                    }
                }
            }
        }

        info!("Loaded {} voice sources", speakers.len());
        Ok(speakers)
    }

    pub fn synthesize(
        &mut self,
        synthesis_task_json: &str,
        cancel_token: &Arc<AtomicBool>,
    ) -> anyhow::Result<String> {
        info!(
            "Starting synthesis. payload_bytes={}",
            synthesis_task_json.len()
        );
        let (payload, prepared_scores, tunelab_start_in_synthesis_time) =
            Self::prepare_synthesis_input(synthesis_task_json).inspect_err(|e| {
                error!("Failed to prepare synthesis input: {}", e);
            })?;
        let synthesis_log_prefix = self.create_synthesis_log_prefix()?;

        let timings = self.synthesize_timing(
            &payload.voice_id,
            &prepared_scores.waveform_score,
            synthesis_log_prefix.as_deref(),
            cancel_token,
        )?;
        let mapped_phoneme_groups =
            self.map_phonemes_to_notes(&prepared_scores.waveform_score, &timings)?;
        let waveform_phoneme_groups = Self::merge_phonemes_with_payload(
            &payload,
            &prepared_scores,
            &mapped_phoneme_groups,
            tunelab_start_in_synthesis_time,
        )?;
        let waveform_phonemes = waveform_phoneme_groups
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>();
        let f0_phonemes = Self::build_f0_phonemes(&prepared_scores, &waveform_phoneme_groups)?
            .into_iter()
            .flatten()
            .collect::<Vec<_>>();

        let style_f0_score =
            Self::transpose_score_pitches(&prepared_scores.f0_score, payload.style_shift);
        let inferred_f0_values = self.synthesize_f0(
            &payload.voice_id,
            &style_f0_score,
            &f0_phonemes,
            synthesis_log_prefix.as_deref(),
            cancel_token,
        )?;
        // Infer f0 on style-shifted notes, then shift f0 back to the original key.
        let f0_values = Self::shift_f0_by_semitones(&inferred_f0_values, -payload.style_shift);

        let mapped_f0_values = Self::apply_payload_pitch_to_f0(
            &payload.pitch,
            &f0_values,
            tunelab_start_in_synthesis_time,
        );
        let mut shifted_mapped_f0_values =
            Self::shift_f0_by_cents(&mapped_f0_values, payload.pitch_shift_cents);
        Self::truncate_f0_to_timing(&mut shifted_mapped_f0_values, &waveform_phonemes);

        let style_waveform_score =
            Self::transpose_score_pitches(&prepared_scores.waveform_score, payload.style_shift);
        let waveform_score =
            Self::transpose_score_pitches(&style_waveform_score, payload.waveform_style_shift);
        let wav_data = self.synthesize_waveform(
            &payload.voice_id,
            &waveform_score,
            &waveform_phonemes,
            &shifted_mapped_f0_values,
            synthesis_log_prefix.as_deref(),
            cancel_token,
        )?;
        let response = Self::build_synthesis_response(
            &payload,
            &shifted_mapped_f0_values,
            &waveform_phoneme_groups,
            wav_data,
            tunelab_start_in_synthesis_time,
        );

        let response_json = serde_json::to_string(&response).inspect_err(|e| {
            error!("Failed to serialize synthesis response: {}", e);
        })?;
        info!("Synthesis completed successfully");
        Ok(response_json)
    }

    fn build_log_path(dll_path: &Path) -> PathBuf {
        dll_path.join(LOG_FILE_NAME)
    }

    fn create_synthesis_log_prefix(&self) -> anyhow::Result<Option<PathBuf>> {
        if !self.preserve_synthesis_files {
            return Ok(None);
        }

        let log_dir = self.dll_path.join("synthesis_log");
        std::fs::create_dir_all(&log_dir).map_err(|e| {
            anyhow::anyhow!(
                "Failed to create synthesis log directory at {}: {}",
                log_dir.display(),
                e
            )
        })?;
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|e| anyhow::anyhow!("System clock is before the UNIX epoch: {}", e))?
            .as_nanos();
        let prefix = log_dir.join(timestamp.to_string());
        info!(
            "Preserving synthesis files with prefix: {}",
            prefix.display()
        );
        Ok(Some(prefix))
    }

    fn transpose_score_pitches(
        score: &crate::neutrino_score::Score,
        semitones: f64,
    ) -> crate::neutrino_score::Score {
        if !semitones.is_finite() || semitones.abs() < f64::EPSILON {
            return score.clone();
        }
        let delta = semitones.round() as i32;
        if delta == 0 {
            return score.clone();
        }

        let mut transposed = score.clone();
        for note in &mut transposed.notes {
            note.pitch = note.pitch.map(|p| {
                let shifted = (p as i32 + delta).clamp(0, 127);
                shifted as u8
            });
        }
        transposed
    }

    fn shift_f0_by_semitones(f0_values: &[f32], semitones: f64) -> Vec<f32> {
        if !semitones.is_finite() || semitones.abs() < f64::EPSILON {
            return f0_values.to_vec();
        }
        let ratio = 2.0_f32.powf((semitones as f32) / 12.0);
        f0_values
            .iter()
            .map(|&f0| {
                if f0.is_finite() && f0 > 0.0 {
                    f0 * ratio
                } else {
                    f0
                }
            })
            .collect()
    }

    fn shift_f0_by_cents(f0_values: &[f32], cents: f64) -> Vec<f32> {
        if !cents.is_finite() || cents.abs() < f64::EPSILON {
            return f0_values.to_vec();
        }
        Self::shift_f0_by_semitones(f0_values, cents / 100.0)
    }

    fn truncate_f0_to_timing(
        f0_values: &mut Vec<f32>,
        timings: &[crate::synthesizer::TimingLabel],
    ) {
        const FRAME_DURATION_NS: u64 = 10_000_000;
        let end_time_ns = timings
            .last()
            .expect("waveform timings must contain a trailing pause")
            .end_time_ns;
        let expected_frames = end_time_ns
            .checked_add(FRAME_DURATION_NS / 2)
            .expect("waveform timing end must fit in nanoseconds")
            / FRAME_DURATION_NS;
        let expected_frames =
            usize::try_from(expected_frames).expect("waveform frame count must fit in usize");
        if f0_values.len() > expected_frames {
            info!(
                "Truncating f0 from {} to {} frames to match waveform timing",
                f0_values.len(),
                expected_frames
            );
            f0_values.truncate(expected_frames);
        }
    }

    fn prepare_synthesis_input(
        synthesis_task_json: &str,
    ) -> anyhow::Result<(
        crate::synthesizer::SynthesisTaskPayload,
        crate::synthesizer::PreparedScores,
        f64,
    )> {
        let payload =
            serde_json::from_str::<crate::synthesizer::SynthesisTaskPayload>(synthesis_task_json)
                .map_err(|e| anyhow::anyhow!("Failed to parse synthesis task payload: {}", e))?;
        let prepared_scores = crate::synthesizer::prepare_scores(&payload.notes)?;
        let tunelab_start_in_synthesis_time =
            (prepared_scores.f0_score.notes[1].start_time_ns as f64 / 1e9)
                - payload.notes[0].start_time;
        Ok((payload, prepared_scores, tunelab_start_in_synthesis_time))
    }

    fn merge_phonemes_with_payload(
        payload: &crate::synthesizer::SynthesisTaskPayload,
        prepared_scores: &crate::synthesizer::PreparedScores,
        mapped_phoneme_groups: &[Vec<crate::synthesizer::TimingLabel>],
        tunelab_start_in_synthesis_time: f64,
    ) -> anyhow::Result<Vec<Vec<crate::synthesizer::TimingLabel>>> {
        if mapped_phoneme_groups.len() != prepared_scores.waveform_note_indices.len() + 2 {
            anyhow::bail!("Waveform timing groups do not match the prepared score");
        }

        let mut merged_phoneme_groups = vec![Vec::new(); payload.notes.len() + 2];
        merged_phoneme_groups[0] = mapped_phoneme_groups[0].clone();
        merged_phoneme_groups[payload.notes.len() + 1] = mapped_phoneme_groups
            .last()
            .expect("prepared score must contain a trailing pause")
            .clone();

        for (waveform_note_index, &payload_note_index) in
            prepared_scores.waveform_note_indices.iter().enumerate()
        {
            let synthesized_phonemes = &mapped_phoneme_groups[waveform_note_index + 1];
            let note = &payload.notes[payload_note_index];
            let mut merged = if note.phonemes.len() != synthesized_phonemes.len() {
                synthesized_phonemes.clone()
            } else {
                note.phonemes
                    .iter()
                    .map(|phoneme| crate::synthesizer::TimingLabel {
                        start_time_ns: ((tunelab_start_in_synthesis_time + phoneme.start_time)
                            * 1e9) as u64,
                        end_time_ns: ((tunelab_start_in_synthesis_time + phoneme.end_time) * 1e9)
                            as u64,
                        phoneme: phoneme.symbol.clone(),
                    })
                    .collect()
            };

            if prepared_scores
                .continuations
                .iter()
                .flatten()
                .any(|continuation| continuation.head_note_index == payload_note_index)
            {
                let inferred_end = synthesized_phonemes
                    .last()
                    .ok_or_else(|| anyhow::anyhow!("Continuation head has no timing phonemes"))?
                    .end_time_ns;
                let final_phoneme = merged
                    .last_mut()
                    .ok_or_else(|| anyhow::anyhow!("Continuation head has no merged phonemes"))?;
                final_phoneme.end_time_ns = inferred_end;
            }

            merged_phoneme_groups[payload_note_index + 1] = merged;
        }

        Ok(merged_phoneme_groups)
    }

    fn build_f0_phonemes(
        prepared_scores: &crate::synthesizer::PreparedScores,
        waveform_phoneme_groups: &[Vec<crate::synthesizer::TimingLabel>],
    ) -> anyhow::Result<Vec<Vec<crate::synthesizer::TimingLabel>>> {
        if waveform_phoneme_groups.len() != prepared_scores.continuations.len() + 2 {
            anyhow::bail!("Waveform phoneme groups do not match the synthesis payload");
        }

        let note_ranges = crate::neutrino_score::compute_note_time_ranges_ns(
            &prepared_scores.f0_score.notes,
            prepared_scores.f0_score.tempo,
        );
        let mut f0_phoneme_groups = waveform_phoneme_groups.to_vec();
        let last_continuations = prepared_scores
            .continuations
            .iter()
            .enumerate()
            .filter_map(|(index, continuation)| {
                continuation.as_ref().map(|c| (c.head_note_index, index))
            })
            .collect::<std::collections::HashMap<_, _>>();

        for (note_index, continuation) in prepared_scores.continuations.iter().enumerate() {
            let Some(continuation) = continuation else {
                continue;
            };
            let head_index = continuation.head_note_index;
            let last_index = last_continuations[&head_index];
            let head_phoneme = waveform_phoneme_groups[head_index + 1]
                .last()
                .ok_or_else(|| anyhow::anyhow!("Continuation head has no phonemes"))?;
            let score_start = note_ranges[head_index + 1].0;
            let score_end = note_ranges[last_index + 1].1;
            if score_end <= score_start || head_phoneme.end_time_ns <= head_phoneme.start_time_ns {
                anyhow::bail!("Continuation head and score must have positive durations");
            }
            let rescale = note_ranges[head_index + 2].0 <= head_phoneme.start_time_ns
                || note_ranges[last_index + 1].0 >= head_phoneme.end_time_ns;
            let split_time = |time_ns: u64| {
                if !rescale {
                    return time_ns;
                }
                // Fit every pitch-bearing slice inside the original vowel when the
                // score boundaries would overlap the following phoneme or create empty slices.
                head_phoneme.start_time_ns
                    + (((time_ns - score_start) as u128
                        * (head_phoneme.end_time_ns - head_phoneme.start_time_ns) as u128)
                        / (score_end - score_start) as u128) as u64
            };
            let start_time_ns = split_time(note_ranges[note_index + 1].0);
            let end_time_ns = if note_index == last_index {
                head_phoneme.end_time_ns
            } else {
                split_time(note_ranges[note_index + 2].0)
            };
            if note_index == head_index + 1 {
                f0_phoneme_groups[head_index + 1]
                    .last_mut()
                    .expect("continuation head must have phonemes")
                    .end_time_ns = start_time_ns;
            }
            f0_phoneme_groups[note_index + 1] = vec![crate::synthesizer::TimingLabel {
                start_time_ns,
                end_time_ns,
                phoneme: continuation.phoneme.clone(),
            }];
        }

        Ok(f0_phoneme_groups)
    }

    fn apply_payload_pitch_to_f0(
        pitch: &crate::synthesizer::PitchPayload,
        f0_values: &[f32],
        tunelab_start_in_synthesis_time: f64,
    ) -> Vec<f32> {
        const F0_FRAME_RATE_HZ: f64 = 99.84;
        let mut mapped_f0_values = f0_values.to_vec();

        // NOTE: f0 frame = 99.84 Hz
        for ((time_before, midi_before), (time_after, midi_after)) in
            pitch.times.iter().zip(pitch.values.iter()).tuple_windows()
        {
            if !midi_before.is_finite() || !midi_after.is_finite() {
                continue;
            }
            let before_time_in_synthesis = *time_before + tunelab_start_in_synthesis_time;
            let next_time_in_synthesis = *time_after + tunelab_start_in_synthesis_time;
            if next_time_in_synthesis <= before_time_in_synthesis {
                continue;
            }
            let first_frame = (before_time_in_synthesis * F0_FRAME_RATE_HZ).ceil() as i64;
            let last_frame = (next_time_in_synthesis * F0_FRAME_RATE_HZ).floor() as i64;
            let frame_iter: Box<dyn Iterator<Item = i64>> = if first_frame <= last_frame {
                Box::new(first_frame..=last_frame)
            } else {
                let nearest =
                    ((before_time_in_synthesis + next_time_in_synthesis) * 0.5 * F0_FRAME_RATE_HZ)
                        .round() as i64;
                Box::new(std::iter::once(nearest))
            };
            for frame in frame_iter {
                if frame < 0 {
                    continue;
                }
                let frame_time = frame as f64 / F0_FRAME_RATE_HZ;
                let t = (frame_time - before_time_in_synthesis)
                    / (next_time_in_synthesis - before_time_in_synthesis);
                let interpolated_midi = midi_before.0 + t * (midi_after.0 - midi_before.0);
                let index = frame as usize;
                let f0_value = crate::synthesizer::midi_to_freq(interpolated_midi as f32);
                if index < mapped_f0_values.len() {
                    mapped_f0_values[index] = f0_value;
                }
            }
        }

        mapped_f0_values
    }

    fn build_note_phonemes(
        phoneme_groups: &[Vec<crate::synthesizer::TimingLabel>],
        tunelab_start_in_synthesis_time: f64,
    ) -> Vec<crate::synthesizer::NotePhonemes> {
        phoneme_groups
            .iter()
            .enumerate()
            .filter_map(|(i, phonemes)| {
                if i == 0 || i == phoneme_groups.len() - 1 {
                    // 最初と最後のグループはpauなのでスキップ
                    None
                } else {
                    Some(crate::synthesizer::NotePhonemes {
                        note_index: i - 1,
                        phonemes: phonemes
                            .iter()
                            .map(|p| crate::synthesizer::SynthesizedPhoneme {
                                start_time: (p.start_time_ns as f64) / 1e9
                                    - tunelab_start_in_synthesis_time,
                                end_time: (p.end_time_ns as f64) / 1e9
                                    - tunelab_start_in_synthesis_time,
                                symbol: p.phoneme.clone(),
                            })
                            .collect(),
                    })
                }
            })
            .collect()
    }

    fn build_synthesis_response(
        payload: &crate::synthesizer::SynthesisTaskPayload,
        f0_values: &[f32],
        phoneme_groups: &[Vec<crate::synthesizer::TimingLabel>],
        wav_data: WavData,
        tunelab_start_in_synthesis_time: f64,
    ) -> crate::synthesizer::SynthesisResponse {
        let pitch_times = (0..f0_values.len())
            .map(|i| (i as f64) / 99.84 - tunelab_start_in_synthesis_time)
            .collect::<Vec<_>>();
        let pitch_values = f0_values
            .iter()
            .map(|&f| crate::synthesizer::freq_to_midi(f) as f64)
            .collect::<Vec<_>>();
        let mut skipped_pitches = pitch_values
            .iter()
            .map(|&midi| !midi.is_finite())
            .collect::<Vec<_>>();

        for (i, (left, current, right)) in pitch_values.iter().tuple_windows().enumerate() {
            if left == current && current == right && !skipped_pitches[i + 1] {
                skipped_pitches[i] = true;
            }
        }

        let mono_samples = if wav_data.0.channels == 1 {
            wav_data.1
        } else {
            wav_data
                .1
                .chunks_exact(wav_data.0.channels as usize)
                .map(|frame| frame.iter().sum::<f32>() / (wav_data.0.channels as f32))
                .collect()
        };

        crate::synthesizer::SynthesisResponse {
            start_time: -tunelab_start_in_synthesis_time,
            sample_rate: wav_data.0.sample_rate as _,
            sample_count: mono_samples.len() as _,
            samples: mono_samples,
            pitch_times: pitch_times
                .iter()
                .zip(skipped_pitches.iter())
                .filter_map(|(&t, &skipped)| if skipped { None } else { Some(t) })
                .collect(),
            pitch_values: pitch_values
                .iter()
                .zip(skipped_pitches.iter())
                .filter_map(|(&midi, &skipped)| if skipped { None } else { Some(midi) })
                .collect(),
            note_phonemes: Self::build_note_phonemes(
                phoneme_groups,
                tunelab_start_in_synthesis_time,
            ),
            note_count: payload.notes.len(),
            phoneme_count: phoneme_groups.iter().map(Vec::len).sum(),
            property_count: 0, // 今のところプロパティは返さない
        }
    }

    fn synthesize_timing(
        &mut self,
        voice_id: &str,
        score: &crate::neutrino_score::Score,
        synthesis_log_prefix: Option<&Path>,
        cancel_token: &Arc<AtomicBool>,
    ) -> anyhow::Result<Vec<crate::synthesizer::TimingLabel>> {
        let label_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary label file: {}", e))?;
        let label_path = label_file.path().to_string_lossy().to_string();
        for label in crate::neutrino_score::compose_labels_from_score(score)? {
            // HTS label timing uses 100ns units.
            let start_time_100ns = label.start_time_ns / 100;
            let end_time_100ns = label.end_time_ns / 100;
            writeln!(
                &label_file,
                "{} {} {}",
                start_time_100ns, end_time_100ns, label.label,
            )
            .map_err(|e| anyhow::anyhow!("Failed to write to label file: {}", e))?;
        }
        let generated_label_file = tempfile::NamedTempFile::new().map_err(|e| {
            anyhow::anyhow!("Failed to create temporary generated label file: {}", e)
        })?;
        let generated_label_path = generated_label_file.path().to_string_lossy().to_string();
        let melspec_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary melspec file: {}", e))?;
        let melspec_path = melspec_file.path().to_string_lossy().to_string();
        let f0_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary f0 file: {}", e))?;
        let f0_path = f0_file.path().to_string_lossy().to_string();
        let generated_wav_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary wav file: {}", e))?;
        let generated_wav_path = generated_wav_file.path().to_string_lossy().to_string();
        let model_dir = self.neutrino_path.join("model").join(voice_id);
        let model_dir = model_dir.to_string_lossy().to_string();
        let cpu_count = num_cpus::get().to_string();
        self.invoke_client_and_preserve_files(
            &[
                label_path.as_str(),
                generated_label_path.as_str(),
                f0_path.as_str(),
                melspec_path.as_str(),
                generated_wav_path.as_str(),
                model_dir.as_str(),
                "-n",
                cpu_count.as_str(),
                "-m",
                "-t",
                "--skip-melspec",
                "--skip-f0",
                "--skip-wav",
            ],
            cancel_token,
            synthesis_log_prefix,
            [
                label_file.path(),
                generated_label_file.path(),
                f0_file.path(),
                melspec_file.path(),
                generated_wav_file.path(),
            ],
        )?;
        let label_data = std::fs::read_to_string(generated_label_path)
            .map_err(|e| anyhow::anyhow!("Failed to read generated label file: {}", e))?;
        let labels = crate::synthesizer::parse_timing_label_file(&label_data)?;

        Ok(labels)
    }

    fn map_phonemes_to_notes(
        &self,
        score: &crate::neutrino_score::Score,
        timings: &[crate::synthesizer::TimingLabel],
    ) -> anyhow::Result<Vec<Vec<crate::synthesizer::TimingLabel>>> {
        let mut timing_labels_iter = timings.iter();
        score
            .notes
            .iter()
            .map(|note| {
                let phonemes = note
                    .phonemes
                    .iter()
                    .map(|_| timing_labels_iter.next().ok_or_else(|| {
                        anyhow::anyhow!(
                            "Not enough timing labels for the number of phonemes in the score. Note start time: {} ns",
                            note.start_time_ns
                        )
                    }).cloned())
                    .collect::<anyhow::Result<Vec<_>>>()?;
                Ok(phonemes)
            })
            .collect::<anyhow::Result<Vec<Vec<crate::synthesizer::TimingLabel>>>>()
    }

    fn synthesize_f0(
        &mut self,
        voice_id: &str,
        score: &crate::neutrino_score::Score,
        timings: &[crate::synthesizer::TimingLabel],
        synthesis_log_prefix: Option<&Path>,
        cancel_token: &Arc<AtomicBool>,
    ) -> anyhow::Result<Vec<f32>> {
        let label_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary label file: {}", e))?;
        let label_path = label_file.path().to_string_lossy().to_string();
        for label in crate::neutrino_score::compose_labels_from_score(score)? {
            // HTS label timing uses 100ns units.
            let start_time_100ns = label.start_time_ns / 100;
            let end_time_100ns = label.end_time_ns / 100;
            writeln!(
                &label_file,
                "{} {} {}",
                start_time_100ns, end_time_100ns, label.label,
            )
            .map_err(|e| anyhow::anyhow!("Failed to write to label file: {}", e))?;
        }
        let generated_label_file = tempfile::NamedTempFile::new().map_err(|e| {
            anyhow::anyhow!("Failed to create temporary generated label file: {}", e)
        })?;
        let generated_label_path = generated_label_file.path().to_string_lossy().to_string();
        for label in timings {
            let start_time_100ns = label.start_time_ns / 100;
            let end_time_100ns = label.end_time_ns / 100;
            writeln!(
                &generated_label_file,
                "{} {} {}",
                start_time_100ns, end_time_100ns, label.phoneme,
            )
            .map_err(|e| anyhow::anyhow!("Failed to write to generated label file: {}", e))?;
        }
        let f0_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary f0 file: {}", e))?;
        let f0_path = f0_file.path().to_string_lossy().to_string();
        let melspec_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary melspec file: {}", e))?;
        let melspec_path = melspec_file.path().to_string_lossy().to_string();
        let generated_wav_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary wav file: {}", e))?;
        let generated_wav_path = generated_wav_file.path().to_string_lossy().to_string();
        let model_dir = self.neutrino_path.join("model").join(voice_id);
        let model_dir = model_dir.to_string_lossy().to_string();
        let cpu_count = num_cpus::get().to_string();
        self.invoke_client_and_preserve_files(
            &[
                label_path.as_str(),
                generated_label_path.as_str(),
                f0_path.as_str(),
                melspec_path.as_str(),
                generated_wav_path.as_str(),
                model_dir.as_str(),
                "-n",
                cpu_count.as_str(),
                "-m",
                "-t",
                "--skip-timing",
                "--skip-melspec",
                "--skip-wav",
            ],
            cancel_token,
            synthesis_log_prefix,
            [
                label_file.path(),
                generated_label_file.path(),
                f0_file.path(),
                melspec_file.path(),
                generated_wav_file.path(),
            ],
        )?;
        let f0_data = std::fs::read(&f0_path)
            .map_err(|e| anyhow::anyhow!("Failed to read generated f0 file: {}", e))?;
        let f0_values = f0_data
            .as_chunks::<4>()
            .0
            .into_iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        Ok(f0_values)
    }

    fn synthesize_waveform(
        &mut self,
        voice_id: &str,
        score: &crate::neutrino_score::Score,
        timings: &[crate::synthesizer::TimingLabel],
        f0_values: &[f32],
        synthesis_log_prefix: Option<&Path>,
        cancel_token: &Arc<AtomicBool>,
    ) -> anyhow::Result<WavData> {
        let label_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary label file: {}", e))?;
        let label_path = label_file.path().to_string_lossy().to_string();
        for label in crate::neutrino_score::compose_labels_from_score(score)? {
            // HTS label timing uses 100ns units.
            let start_time_100ns = label.start_time_ns / 100;
            let end_time_100ns = label.end_time_ns / 100;
            writeln!(
                &label_file,
                "{} {} {}",
                start_time_100ns, end_time_100ns, label.label,
            )
            .map_err(|e| anyhow::anyhow!("Failed to write to label file: {}", e))?;
        }
        let generated_label_file = tempfile::NamedTempFile::new().map_err(|e| {
            anyhow::anyhow!("Failed to create temporary generated label file: {}", e)
        })?;
        let generated_label_path = generated_label_file.path().to_string_lossy().to_string();
        for label in timings {
            let start_time_100ns = label.start_time_ns / 100;
            let end_time_100ns = label.end_time_ns / 100;
            writeln!(
                &generated_label_file,
                "{} {} {}",
                start_time_100ns, end_time_100ns, label.phoneme,
            )
            .map_err(|e| anyhow::anyhow!("Failed to write to generated label file: {}", e))?;
        }
        let f0_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary f0 file: {}", e))?;
        let f0_path = f0_file.path().to_string_lossy().to_string();
        let mut buf_writer = std::io::BufWriter::new(&f0_file);
        for &f0 in f0_values {
            buf_writer.write_all(&f0.to_le_bytes()).map_err(|e| {
                anyhow::anyhow!("Failed to write f0 value to temporary f0 file: {}", e)
            })?;
        }
        buf_writer.flush().map_err(|e| {
            anyhow::anyhow!("Failed to flush temporary f0 file after writing: {}", e)
        })?;
        let melspec_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary melspec file: {}", e))?;
        let melspec_path = melspec_file.path().to_string_lossy().to_string();
        let generated_wav_file = tempfile::NamedTempFile::new()
            .map_err(|e| anyhow::anyhow!("Failed to create temporary wav file: {}", e))?;
        let generated_wav_path = generated_wav_file.path().to_string_lossy().to_string();
        let model_dir = self.neutrino_path.join("model").join(voice_id);
        let model_dir = model_dir.to_string_lossy().to_string();
        let cpu_count = num_cpus::get().to_string();
        self.invoke_client_and_preserve_files(
            &[
                label_path.as_str(),
                generated_label_path.as_str(),
                f0_path.as_str(),
                melspec_path.as_str(),
                generated_wav_path.as_str(),
                model_dir.as_str(),
                "-n",
                cpu_count.as_str(),
                "-m",
                "-t",
                "--skip-timing",
                "--skip-f0",
            ],
            cancel_token,
            synthesis_log_prefix,
            [
                label_file.path(),
                generated_label_file.path(),
                f0_file.path(),
                melspec_file.path(),
                generated_wav_file.path(),
            ],
        )?;
        let (wav_header, samples) =
            wav_io::read_from_file(std::fs::File::open(&generated_wav_path)?)
                .map_err(|e| anyhow::anyhow!("Failed to parse generated wav data: {}", e))?;
        Ok((wav_header, samples))
    }

    fn invoke_client_and_preserve_files(
        &mut self,
        args: &[&str],
        cancel_token: &Arc<AtomicBool>,
        synthesis_log_prefix: Option<&Path>,
        synthesis_files: [&Path; 5],
    ) -> anyhow::Result<String> {
        let client_result = self.invoke_client(args, cancel_token);
        if let Some(prefix) = synthesis_log_prefix {
            if let Err(e) = Self::preserve_synthesis_files(prefix, synthesis_files) {
                if client_result.is_ok() {
                    return Err(e);
                }
                error!(
                    "Failed to preserve synthesis files after client failure: {}",
                    e
                );
            }
        }
        client_result
    }

    fn preserve_synthesis_files(prefix: &Path, files: [&Path; 5]) -> anyhow::Result<()> {
        for (extension, source) in ["lab", "timing.lab", "f0", "melspec", "wav"]
            .into_iter()
            .zip(files)
        {
            let destination = prefix.with_extension(extension);
            std::fs::copy(source, &destination).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to preserve {} at {}: {}",
                    source.display(),
                    destination.display(),
                    e
                )
            })?;
        }
        Ok(())
    }

    fn invoke_client(
        &mut self,
        args: &[&str],
        cancel_token: &Arc<AtomicBool>,
    ) -> anyhow::Result<String> {
        self.spawn_server()?;
        let client_path = std::path::Path::new(&self.neutrino_path)
            .join("bin")
            .join(NEUTRINO_CLIENT_FILENAME);
        info!("Invoking Neutrino client with args: {}", args.join(" "));
        if !client_path.exists() {
            error!(
                "Neutrino client executable not found at: {}",
                client_path.display()
            );
            return Err(anyhow::anyhow!(
                "Neutrino client executable not found at: {}",
                client_path.display()
            ));
        }

        let mut child = std::process::Command::new(client_path)
            .args(args)
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("Failed to execute Neutrino client: {}", e))?;

        let mut cancel_deadline = None;

        loop {
            if cancel_token.load(Ordering::SeqCst) {
                cancel_deadline.get_or_insert_with(|| {
                    info!("Cancellation detected while waiting for Neutrino client");
                    Instant::now() + CANCEL_GRACE_PERIOD
                });
            }

            if let Some(status) = child
                .try_wait()
                .map_err(|e| anyhow::anyhow!("Failed to wait for Neutrino client: {}", e))?
            {
                let output = child.wait_with_output().map_err(|e| {
                    anyhow::anyhow!("Failed to collect Neutrino client output: {}", e)
                })?;
                debug!(
                    "Neutrino client exited success={} stdout_bytes={} stderr_bytes={}",
                    status.success(),
                    output.stdout.len(),
                    output.stderr.len()
                );
                return Self::parse_client_output(status.success(), &output.stdout, &output.stderr);
            }

            if let Some(deadline) = cancel_deadline {
                if Instant::now() >= deadline {
                    error!(
                        "Neutrino client did not finish within {:?} after cancellation",
                        CANCEL_GRACE_PERIOD
                    );
                    if let Err(e) = child.kill() {
                        error!("Failed to kill Neutrino client process: {}", e);
                    } else {
                        info!("Killed Neutrino client process after cancellation timeout");
                    }
                    let _ = child.wait();
                    self.restart_server()?;
                    return Err(anyhow::anyhow!(
                        "Synthesis cancelled after timeout; Neutrino server restarted"
                    ));
                }
            }

            std::thread::sleep(CLIENT_POLL_INTERVAL);
        }
    }

    fn parse_client_output(success: bool, stdout: &[u8], stderr: &[u8]) -> anyhow::Result<String> {
        if success {
            let output = String::from_utf8_lossy(stdout).to_string();
            if output.contains("Error: ") || output.contains("Recv failed: ") {
                Err(anyhow::anyhow!("Neutrino client error: {}", output))
            } else {
                Ok(output)
            }
        } else {
            Err(anyhow::anyhow!(
                "Neutrino client error: {}",
                String::from_utf8_lossy(stderr)
            ))
        }
    }

    fn try_shutdown_server(&mut self) -> anyhow::Result<()> {
        let client_path = std::path::Path::new(&self.neutrino_path)
            .join("bin")
            .join(NEUTRINO_CLIENT_FILENAME);
        info!("Sending shutdown command to Neutrino server");
        if !client_path.exists() {
            error!(
                "Neutrino client executable not found at: {}",
                client_path.display()
            );
            return Err(anyhow::anyhow!(
                "Neutrino client executable not found at: {}",
                client_path.display()
            ));
        }

        let mut child = std::process::Command::new(client_path)
            .arg("shutdown")
            .creation_flags(0x08000000) // CREATE_NO_WINDOW
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| anyhow::anyhow!("Failed to execute Neutrino client shutdown: {}", e))?;
        let deadline = Instant::now() + SERVER_SHUTDOWN_TIMEOUT;

        loop {
            if let Some(status) = child.try_wait().map_err(|e| {
                anyhow::anyhow!("Failed to wait for Neutrino shutdown client: {}", e)
            })? {
                let output = child.wait_with_output().map_err(|e| {
                    anyhow::anyhow!("Failed to collect Neutrino shutdown output: {}", e)
                })?;
                let stdout =
                    Self::parse_client_output(status.success(), &output.stdout, &output.stderr)?;
                info!("Neutrino server shutdown response: {}", stdout);
                println!("Neutrino server shutdown response: {}", stdout);
                return Ok(());
            }

            if Instant::now() >= deadline {
                if let Err(e) = child.kill() {
                    error!("Failed to kill Neutrino shutdown client process: {}", e);
                } else {
                    info!("Killed Neutrino shutdown client after timeout");
                }
                let _ = child.wait();
                error!("Timed out waiting for Neutrino server shutdown");
                return Err(anyhow::anyhow!(
                    "Timed out waiting for Neutrino server shutdown"
                ));
            }

            std::thread::sleep(CLIENT_POLL_INTERVAL);
        }
    }

    fn force_kill_server(&mut self) {
        if let Some(server) = self.server.as_mut() {
            if let Err(e) = server.kill() {
                error!("Failed to kill Neutrino server process: {}", e);
            } else {
                info!("Neutrino server process killed successfully");
                println!("Neutrino server process killed successfully");
            }
            let _ = server.wait();
        }
        self.server = None;
    }

    fn stop_server(&mut self) {
        if self.server.is_none() {
            return;
        }

        if let Err(e) = self.try_shutdown_server() {
            error!("Failed to send shutdown command to Neutrino server: {}", e);
            self.force_kill_server();
            return;
        }

        if let Some(server) = self.server.as_mut() {
            let _ = server.wait();
        }
        self.server = None;
    }

    fn restart_server(&mut self) -> anyhow::Result<()> {
        info!("Restarting Neutrino server");
        self.stop_server();
        let result = self.spawn_server();
        if result.is_ok() {
            info!("Neutrino server restarted successfully");
        }
        result
    }

    pub fn shutdown(&mut self) {
        info!("Shutting down engine. dll_dir={}", self.dll_path.display());
        self.stop_server();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn init_logger(dll_path: &Path) {
    let log_path = Engine::build_log_path(dll_path);
    LOGGER_INIT.call_once(|| {
        let mut builder =
            env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"));
        builder.format_timestamp_millis();

        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
        {
            builder.target(env_logger::Target::Pipe(Box::new(file)));
        } else {
            builder.target(env_logger::Target::Pipe(Box::new(std::io::sink())));
        }

        let _ = builder.try_init();
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(
        start_time: f64,
        end_time: f64,
        pitch: i32,
        lyric: &str,
    ) -> crate::synthesizer::SynthesisNotePayload {
        crate::synthesizer::SynthesisNotePayload {
            start_time,
            end_time,
            pitch,
            lyric: lyric.to_string(),
            last_index: None,
            next_index: None,
            properties: std::collections::HashMap::new(),
            phonemes: Vec::new(),
        }
    }

    fn timing(
        start_time_ns: u64,
        end_time_ns: u64,
        phoneme: &str,
    ) -> crate::synthesizer::TimingLabel {
        crate::synthesizer::TimingLabel {
            start_time_ns,
            end_time_ns,
            phoneme: phoneme.to_string(),
        }
    }

    #[test]
    fn preserves_synthesis_files_with_timestamp_extensions() {
        let source_dir = tempfile::tempdir().expect("source directory should be created");
        let destination_dir = tempfile::tempdir().expect("destination directory should be created");
        let sources = [
            ("input", b"label".as_slice()),
            ("timing", b"timing".as_slice()),
            ("f0", b"f0".as_slice()),
            ("melspec", b"melspec".as_slice()),
            ("wav", b"wav".as_slice()),
        ];
        let source_paths = sources
            .iter()
            .map(|(name, contents)| {
                let path = source_dir.path().join(name);
                std::fs::write(&path, contents).expect("source file should be written");
                path
            })
            .collect::<Vec<_>>();
        let prefix = destination_dir.path().join("123456789");

        Engine::preserve_synthesis_files(
            &prefix,
            [
                &source_paths[0],
                &source_paths[1],
                &source_paths[2],
                &source_paths[3],
                &source_paths[4],
            ],
        )
        .expect("synthesis files should be preserved");

        for (extension, expected) in [
            ("lab", b"label".as_slice()),
            ("timing.lab", b"timing".as_slice()),
            ("f0", b"f0".as_slice()),
            ("melspec", b"melspec".as_slice()),
            ("wav", b"wav".as_slice()),
        ] {
            assert_eq!(
                std::fs::read(prefix.with_extension(extension))
                    .expect("preserved file should be readable"),
                expected
            );
        }
    }

    #[test]
    fn truncates_only_excess_f0_frames_to_waveform_timing() {
        let timings = vec![timing(0, 4_256_166_600, "pau")];
        let mut excessive_f0 = vec![0.0; 433];
        Engine::truncate_f0_to_timing(&mut excessive_f0, &timings);
        assert_eq!(excessive_f0.len(), 426);

        let timings = vec![timing(0, 10_500_000_000, "pau")];
        let mut accepted_short_f0 = vec![0.0; 1049];
        Engine::truncate_f0_to_timing(&mut accepted_short_f0, &timings);
        assert_eq!(accepted_short_f0.len(), 1049);
    }

    #[test]
    fn expands_only_f0_phonemes_at_continuation_boundaries() {
        let prepared_scores = crate::synthesizer::prepare_scores(&[
            note(0.0, 0.5, 60, "さ"),
            note(0.5, 1.0, 72, "ー"),
        ])
        .expect("continuation should be prepared");
        let waveform_groups = vec![
            vec![timing(0, 1_000_000_000, "pau")],
            vec![
                timing(1_000_000_000, 1_100_000_000, "s"),
                timing(1_100_000_000, 1_950_000_000, "a"),
            ],
            Vec::new(),
            vec![timing(1_950_000_000, 3_000_000_000, "pau")],
        ];

        let f0_groups = Engine::build_f0_phonemes(&prepared_scores, &waveform_groups)
            .expect("f0 phonemes should be expanded");

        assert_eq!(
            crate::neutrino_score::compose_labels_from_score(&prepared_scores.f0_score)
                .expect("f0 labels should be composed")
                .len(),
            f0_groups.iter().map(Vec::len).sum::<usize>()
        );
        assert_eq!(
            crate::neutrino_score::compose_labels_from_score(&prepared_scores.waveform_score)
                .expect("waveform labels should be composed")
                .len(),
            waveform_groups.iter().map(Vec::len).sum::<usize>()
        );
        assert_eq!(f0_groups[1][1].start_time_ns, 1_100_000_000);
        assert_eq!(f0_groups[1][1].end_time_ns, 1_500_000_000);
        assert_eq!(f0_groups[2].len(), 1);
        assert_eq!(f0_groups[2][0].phoneme, "a");
        assert_eq!(f0_groups[2][0].start_time_ns, 1_500_000_000);
        assert_eq!(f0_groups[2][0].end_time_ns, 1_950_000_000);

        let response_groups = Engine::build_note_phonemes(&waveform_groups, 1.0);
        assert_eq!(response_groups.len(), 2);
        assert_eq!(response_groups[0].phonemes.len(), 2);
        assert_eq!(response_groups[0].phonemes[1].end_time, 0.95);
        assert!(response_groups[1].phonemes.is_empty());
    }

    #[test]
    fn fits_consecutive_continuations_inside_a_short_inferred_vowel() {
        let prepared_scores = crate::synthesizer::prepare_scores(&[
            note(0.0, 0.5, 60, "あ"),
            note(0.5, 1.0, 62, "ー"),
            note(1.0, 1.5, 64, "ー"),
        ])
        .expect("consecutive continuations should be prepared");
        let waveform_groups = vec![
            vec![timing(0, 1_000_000_000, "pau")],
            vec![timing(1_000_000_000, 1_900_000_000, "a")],
            Vec::new(),
            Vec::new(),
            vec![timing(1_900_000_000, 3_500_000_000, "pau")],
        ];

        let f0_groups = Engine::build_f0_phonemes(&prepared_scores, &waveform_groups)
            .expect("consecutive continuations should be expanded");

        assert_eq!(f0_groups[1][0].end_time_ns, 1_300_000_000);
        assert_eq!(f0_groups[2][0].start_time_ns, 1_300_000_000);
        assert_eq!(f0_groups[2][0].end_time_ns, 1_600_000_000);
        assert_eq!(f0_groups[3][0].start_time_ns, 1_600_000_000);
        assert_eq!(f0_groups[3][0].end_time_ns, 1_900_000_000);
    }

    #[test]
    fn continuation_splits_preserve_the_waveform_timeline() {
        let prepared_scores = crate::synthesizer::prepare_scores(&[
            note(0.0, 0.25, 71, "と"),
            note(0.25, 1.0 / 3.0, 73, "-"),
            note(1.0 / 3.0, 5.0 / 12.0, 71, "-"),
            note(5.0 / 12.0, 0.5, 69, "-"),
            note(0.5, 0.75, 66, "そ"),
        ])
        .expect("continuations should be prepared");

        // First case reproduces the logged 167ms overlap; also cover a late vowel
        // onset and a vowel whose end falls exactly on a continuation boundary.
        for (vowel_start, vowel_end) in [
            (1_002_000_000, 1_333_000_000),
            (1_300_000_000, 1_450_000_000),
            (1_002_000_000, 1_250_000_000),
        ] {
            let waveform_groups = vec![
                vec![timing(0, 942_000_000, "pau")],
                vec![
                    timing(942_000_000, vowel_start, "t"),
                    timing(vowel_start, vowel_end, "o"),
                ],
                Vec::new(),
                Vec::new(),
                Vec::new(),
                vec![
                    timing(vowel_end, 1_507_000_000, "s"),
                    timing(1_507_000_000, 1_681_000_000, "o"),
                ],
                vec![timing(1_681_000_000, 2_750_000_000, "pau")],
            ];
            let f0_groups = Engine::build_f0_phonemes(&prepared_scores, &waveform_groups)
                .expect("continuations should fit inside the inferred vowel");
            let f0_phonemes = f0_groups.iter().flatten().collect::<Vec<_>>();

            assert_eq!(
                f0_phonemes.len(),
                crate::neutrino_score::compose_labels_from_score(&prepared_scores.f0_score)
                    .expect("f0 labels should be composed")
                    .len()
            );
            for phoneme in &f0_phonemes {
                assert!(phoneme.start_time_ns < phoneme.end_time_ns);
            }
            for pair in f0_phonemes.windows(2) {
                assert_eq!(pair[0].end_time_ns, pair[1].start_time_ns);
            }
            assert_eq!(
                f0_phonemes
                    .iter()
                    .map(|p| p.end_time_ns - p.start_time_ns)
                    .sum::<u64>(),
                2_750_000_000
            );
            assert_eq!(f0_groups[5][0].start_time_ns, vowel_end);
            assert_eq!(f0_groups[6][0].start_time_ns, 1_681_000_000);
        }
    }
}
