//! From captured stereo blocks to transcript segments.
//!
//! The two channels are transcribed independently. That is not an
//! optimisation — it is the attribution model: the mic channel is where the
//! Operator is and the system channel is everyone else (ADR-0029 as
//! amended), so keeping them separate is what lets M1 label speech at all
//! before Diarization exists.

use evertranscript_protocol::AudioChannel;
use tracing::debug;

use evertranscript_protocol::ChineseScript;

use super::Transcriber;
use super::vad::ChunkPolicy;
use super::vad::Chunker;
use super::vad::EnergyDetector;
use super::whisper::WHISPER_RATE;
use crate::audio::SAMPLE_RATE;
use crate::audio::StereoBlock;
use crate::audio::aec;
use crate::audio::dsp;

/// One transcribed span, ready to become a row in the record.
#[derive(Debug, Clone, PartialEq)]
pub struct TranscribedSegment {
    pub channel: AudioChannel,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
    pub confidence: f32,
}

/// Below this average token probability, text is treated as invention
/// rather than speech.
const MIN_CONFIDENCE: f32 = 0.25;

/// A mic caption at least this long whose words the far end said at the
/// same time, in this share or more, is the far end heard twice. Measured on
/// two live Meetings (Q362): echoes sit at 1.0, the Operator near 0.
const ECHO_MIN_WORDS: usize = 3;
const ECHO_SHARE: f32 = 0.8;
/// How far before a mic caption a system caption still counts as its source.
const ECHO_LEAD_MS: u64 = 1_000;

/// Runs capture audio through VAD chunking and transcription.
pub struct TranscriptionPipeline {
    mic: Chunker,
    system: Chunker,
    transcriber: Box<dyn Transcriber>,
    /// What each leg's last accepted chunk left behind. One per channel,
    /// because they are different people: sharing it let the Operator's
    /// words steer the far end's decode and the far end's steer theirs,
    /// which is the opposite of the separation this file exists to keep.
    mic_context: Context,
    system_context: Context,
    /// Stateful resamplers, one per leg for the life of the Meeting.
    /// Rebuilding them per block loses the filter state at every boundary —
    /// the 173%-amplitude bug the DSP tests guard against.
    mic_resampler: Option<dsp::StreamResampler>,
    system_resampler: Option<dsp::StreamResampler>,
    /// Loudness conditioning, applied to what reaches the *model* rather
    /// than to what is stored: the file on disk stays as captured, so
    /// Enhance can re-derive from unmodified audio later (ADR-0019).
    mic_loudness: Option<dsp::LoudnessNormalizer>,
    system_loudness: Option<dsp::LoudnessNormalizer>,
    /// Removes the far end from the microphone leg on speakerphone. Costs
    /// nothing on headphones, where it converges to doing nothing at all.
    echo: Option<aec::EchoCanceller>,
    /// Which Han script Mandarin is written in. Read once when the Meeting
    /// starts: changing it mid-recording would leave one transcript written
    /// two ways.
    script: ChineseScript,
    /// Where the audio pushed so far ends on the capture clock.
    received_to_ms: u64,
    /// Whether mic captions that repeat the far end are dropped.
    drop_echoes: bool,
    /// Mic captions waiting until the system leg has decoded everything
    /// that overlaps them, so they can be compared with it.
    held_mic: Vec<TranscribedSegment>,
    /// System captions a held or future mic caption may still overlap:
    /// start, end and words.
    recent_system: Vec<(u64, u64, Vec<String>)>,
}

impl TranscriptionPipeline {
    pub fn new(transcriber: Box<dyn Transcriber>) -> Self {
        Self::with_policy(transcriber, ChunkPolicy::default())
    }

    pub fn with_policy(transcriber: Box<dyn Transcriber>, policy: ChunkPolicy) -> Self {
        Self {
            mic: Chunker::new(WHISPER_RATE, policy, Box::new(EnergyDetector::new())),
            system: Chunker::new(WHISPER_RATE, policy, Box::new(EnergyDetector::new())),
            transcriber,
            mic_context: Context::default(),
            system_context: Context::default(),
            mic_resampler: dsp::StreamResampler::new(SAMPLE_RATE, WHISPER_RATE).ok(),
            system_resampler: dsp::StreamResampler::new(SAMPLE_RATE, WHISPER_RATE).ok(),
            mic_loudness: dsp::LoudnessNormalizer::new(WHISPER_RATE).ok(),
            system_loudness: dsp::LoudnessNormalizer::new(WHISPER_RATE).ok(),
            echo: Some(aec::EchoCanceller::new(WHISPER_RATE)),
            script: ChineseScript::default(),
            received_to_ms: 0,
            drop_echoes: true,
            held_mic: Vec::new(),
            recent_system: Vec::new(),
        }
    }

    /// Sets the Han script Mandarin is recorded in.
    pub fn in_script(mut self, script: ChineseScript) -> Self {
        self.script = script;
        self
    }

    /// Turns echo cancellation off: both the canceller and the drop of mic
    /// captions that repeat the far end.
    ///
    /// Exists so a test can run the same audio both ways: a claim that the
    /// canceller stops the far end being credited to the Operator means
    /// nothing unless the version without it demonstrably fails.
    pub fn without_echo_cancellation(mut self) -> Self {
        self.echo = None;
        self.drop_echoes = false;
        self
    }

    /// Feeds one stereo capture block, returning any segments that completed.
    pub fn push(&mut self, block: &StereoBlock) -> Vec<TranscribedSegment> {
        // A block the recorder could not queue in time leaves a hole in the
        // offsets. Closing it up put every later caption early, by up to 13
        // minutes, and diarization matches captions to voices by time
        // (ADR-0029). Silence keeps the chunkers on the capture clock.
        let start = block.offset.millis();
        let mut segments = Vec::new();
        while self.received_to_ms < start {
            let ms = (start - self.received_to_ms).min(1_000);
            let frames = (SAMPLE_RATE as u64 * ms / 1_000) as usize;
            segments.extend(self.process(&vec![0.0; frames * 2]));
            self.received_to_ms += ms;
        }
        segments.extend(self.process(&block.samples));
        let duration = block.frame_count() as u64 * 1_000 / SAMPLE_RATE as u64;
        self.received_to_ms = self.received_to_ms.max(start + duration);
        segments.sort_by_key(|segment| segment.start_ms);
        segments
    }

    /// Runs interleaved capture-rate audio through both legs.
    fn process(&mut self, interleaved: &[f32]) -> Vec<TranscribedSegment> {
        let (mic, system) = split(interleaved);
        let mut segments = Vec::new();

        // Both legs are resampled before either is chunked, because echo
        // cancellation needs them side by side. They came from one block on
        // one clock and go through identical resamplers, so they stay
        // aligned to the sample — which is the condition the canceller is
        // built on.
        let mut mic_ready = resample(self.mic_resampler.as_mut(), &mic);
        let mut system_ready = resample(self.system_resampler.as_mut(), &system);

        // On speakers the far end comes back in through the microphone, and
        // would otherwise be transcribed a second time as though the
        // Operator had said it. The reference is the system leg at its
        // captured level: normalizing it first would change the very gain
        // the filter is trying to learn.
        if let Some(canceller) = self.echo.as_mut() {
            canceller.process(&mut mic_ready, &system_ready);
        }

        if let Some(loudness) = self.mic_loudness.as_mut() {
            loudness.process(&mut mic_ready);
        }
        for chunk in self.mic.push(&mic_ready) {
            if let Some(segment) = self.transcribe(AudioChannel::Mic, chunk) {
                self.held_mic.push(segment);
            }
        }

        if let Some(loudness) = self.system_loudness.as_mut() {
            loudness.process(&mut system_ready);
        }
        for chunk in self.system.push(&system_ready) {
            if let Some(segment) = self.transcribe(AudioChannel::System, chunk) {
                self.remember(&segment);
                segments.push(segment);
            }
        }
        segments.extend(self.release(self.system.settled_to_ms()));
        segments
    }

    fn remember(&mut self, system: &TranscribedSegment) {
        self.recent_system
            .push((system.start_ms, system.end_ms, words(&system.text)));
    }

    /// Emits the held mic captions that end by `settled_ms`, the point
    /// before which the system leg has nothing left to decode, and drops
    /// those that are the far end heard twice.
    ///
    /// The canceller is the first defence, but on a live Meeting it left
    /// half the mic captions as copies of the far end (Q362), and
    /// diarization then credited them to remote speakers.
    fn release(&mut self, settled_ms: u64) -> Vec<TranscribedSegment> {
        let (ready, held): (Vec<_>, Vec<_>) = std::mem::take(&mut self.held_mic)
            .into_iter()
            .partition(|segment| segment.end_ms <= settled_ms);
        self.held_mic = held;
        let released = ready
            .into_iter()
            .filter(|segment| !self.is_echo(segment))
            .collect();
        // Mic captions arrive in order, so none can start before this.
        let horizon = self
            .held_mic
            .iter()
            .map(|segment| segment.start_ms)
            .fold(self.mic.settled_to_ms(), u64::min);
        self.recent_system
            .retain(|(_, end, _)| end + ECHO_LEAD_MS > horizon);
        released
    }

    fn is_echo(&self, mic: &TranscribedSegment) -> bool {
        let words = words(&mic.text);
        if !self.drop_echoes || words.len() < ECHO_MIN_WORDS {
            return false;
        }
        let heard: std::collections::HashSet<&str> = self
            .recent_system
            .iter()
            .filter(|(start, end, _)| *start < mic.end_ms && end + ECHO_LEAD_MS > mic.start_ms)
            .flat_map(|(_, _, words)| words.iter().map(String::as_str))
            .collect();
        let shared = words
            .iter()
            .filter(|word| heard.contains(word.as_str()))
            .count();
        let echo = shared as f32 >= ECHO_SHARE * words.len() as f32;
        if echo {
            debug!(
                text = mic.text,
                "dropping a mic caption the far end already said"
            );
        }
        echo
    }

    /// Transcribes whatever is still buffered. Called when a Meeting stops,
    /// so the last sentence is not lost (story 5).
    pub fn flush(&mut self) -> Vec<TranscribedSegment> {
        let mut segments = Vec::new();
        if let Some(chunk) = self.mic.flush()
            && let Some(segment) = self.transcribe(AudioChannel::Mic, chunk)
        {
            self.held_mic.push(segment);
        }
        if let Some(chunk) = self.system.flush()
            && let Some(segment) = self.transcribe(AudioChannel::System, chunk)
        {
            self.remember(&segment);
            segments.push(segment);
        }
        segments.extend(self.release(u64::MAX));
        segments.sort_by_key(|segment| segment.start_ms);
        segments
    }

    fn transcribe(
        &mut self,
        channel: AudioChannel,
        chunk: super::vad::SpeechChunk,
    ) -> Option<TranscribedSegment> {
        let (previous, prompted_in) = {
            let context = self.context(channel);
            (context.text.clone(), context.language.clone())
        };

        let mut result = self.decode(&chunk.samples, previous.as_deref())?;

        // A prompt in the wrong language does not merely fail to help: it
        // drags the decode into its own language and the words come back
        // translated, which measured as CER 100% on the first sentence
        // after a switch. What makes it recoverable is that the engine
        // still reports the language it *heard*, so prompt and audio
        // disagreeing is the evidence — and the only cure is to ask again
        // without it. Paid once per switch, not once per chunk.
        if let (Some(prompted_in), Some(heard)) = (prompted_in, result.language.as_deref())
            && prompted_in != heard
        {
            debug!(
                prompted_in,
                heard, "the rolling prompt was in another language; decoding again without it"
            );
            result = self.decode(&chunk.samples, None)?;
        }

        let text = super::filters::clean(&result.text, self.script)?;
        if result.confidence < MIN_CONFIDENCE {
            debug!(
                confidence = result.confidence,
                text, "dropping a low-confidence decode as invention"
            );
            return None;
        }

        let language = result.language.clone();
        let context = self.context(channel);
        context.text = Some(text.clone());
        context.language = language;
        Some(TranscribedSegment {
            channel,
            start_ms: chunk.start_ms,
            end_ms: chunk.end_ms,
            text,
            confidence: result.confidence,
        })
    }

    /// One decode, or `None` with the reason logged. A failed decode costs
    /// one caption; it must not stop capture or the Meeting (ADR-0029 as
    /// amended).
    fn decode(&mut self, samples: &[f32], previous: Option<&str>) -> Option<super::Transcript> {
        match self.transcriber.transcribe(samples, previous) {
            Ok(result) => Some(result),
            Err(error) => {
                debug!(%error, "a chunk failed to transcribe");
                None
            }
        }
    }

    fn context(&mut self, channel: AudioChannel) -> &mut Context {
        match channel {
            AudioChannel::Mic => &mut self.mic_context,
            AudioChannel::System => &mut self.system_context,
        }
    }
}

/// What one leg's last accepted chunk left behind.
#[derive(Default)]
struct Context {
    /// Fed forward as whisper's rolling prompt, so a name or a piece of
    /// jargon transcribed once keeps its spelling through the meeting.
    text: Option<String>,
    /// The language that text was spoken in, so the prompt can be withdrawn
    /// when the speaker changes language rather than corrupting the decode.
    language: Option<String>,
}

/// Lowercase words, for comparing two captions. Han, kana and other scripts
/// written without spaces count one character as one word.
pub(crate) fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    for c in text.chars().flat_map(char::to_lowercase) {
        let unspaced = c >= '\u{2E80}' && c.is_alphanumeric();
        if (c.is_alphanumeric() || c == '\'') && !unspaced {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            words.push(std::mem::take(&mut word));
        }
        if unspaced {
            words.push(c.to_string());
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

/// Splits an interleaved stereo block into its two mono channels.
fn split(interleaved: &[f32]) -> (Vec<f32>, Vec<f32>) {
    let frames = interleaved.len() / 2;
    let mut mic = Vec::with_capacity(frames);
    let mut system = Vec::with_capacity(frames);
    for [left, right] in interleaved.as_chunks::<2>().0 {
        mic.push(*left);
        system.push(*right);
    }
    (mic, system)
}

/// Capture rate down to the rate whisper needs.
///
/// Falls back to plain decimation if the resampler could not be built, so a
/// resampler failure costs quality rather than the transcript.
fn resample(resampler: Option<&mut dsp::StreamResampler>, input: &[f32]) -> Vec<f32> {
    const FACTOR: usize = (SAMPLE_RATE / WHISPER_RATE) as usize;
    match resampler {
        Some(resampler) => resampler.process(input),
        None => input
            .as_chunks::<FACTOR>()
            .0
            .iter()
            .map(|group| group.iter().sum::<f32>() / FACTOR as f32)
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::asr::FakeTranscriber;
    use crate::audio::CaptureOffset;

    fn block(mic_value: f32, system_value: f32, ms: u64) -> StereoBlock {
        let frames = (SAMPLE_RATE as u64 * ms / 1000) as usize;
        let mut samples = Vec::with_capacity(frames * 2);
        for index in 0..frames {
            // A 200 Hz tone scaled per channel, so the gate hears speech.
            let phase = (index as f32 / SAMPLE_RATE as f32 * 200.0 * std::f32::consts::TAU).sin();
            samples.push(phase * mic_value);
            samples.push(phase * system_value);
        }
        StereoBlock {
            offset: CaptureOffset::ZERO,
            samples,
        }
    }

    /// Answers with a scripted (text, language) pair and remembers every
    /// prompt it was handed, so a language switch can be driven without a
    /// model and the prompt itself can be asserted on.
    struct Recording {
        answers: std::collections::VecDeque<(&'static str, &'static str)>,
        prompts: std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>,
    }

    impl Recording {
        fn new(
            answers: impl IntoIterator<Item = (&'static str, &'static str)>,
        ) -> (Self, std::sync::Arc<std::sync::Mutex<Vec<Option<String>>>>) {
            let prompts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let recorder = Self {
                answers: answers.into_iter().collect(),
                prompts: std::sync::Arc::clone(&prompts),
            };
            (recorder, prompts)
        }
    }

    impl Transcriber for Recording {
        fn transcribe(
            &mut self,
            _samples: &[f32],
            previous: Option<&str>,
        ) -> anyhow::Result<crate::asr::Transcript> {
            self.prompts
                .lock()
                .expect("prompts")
                .push(previous.map(str::to_string));
            let (text, language) = self.answers.pop_front().unwrap_or(("", "en"));
            Ok(crate::asr::Transcript {
                text: text.to_string(),
                confidence: 0.9,
                decode_time: std::time::Duration::from_millis(1),
                language: Some(language.to_string()),
            })
        }

        fn describe(&self) -> String {
            "recording".to_string()
        }
    }

    /// Speech on one leg, then a pause long enough to close the chunk.
    fn utterance(
        pipeline: &mut TranscriptionPipeline,
        mic: f32,
        system: f32,
    ) -> Vec<TranscribedSegment> {
        let mut segments = pipeline.push(&block(mic, system, 4_000));
        segments.extend(pipeline.push(&block(0.0, 0.0, 1_500)));
        segments
    }

    #[test]
    fn one_leg_never_steers_the_other() {
        // The legs are different people (ADR-0029 as amended). A single
        // rolling prompt let the Operator's words prime the far end's decode
        // and the far end's prime theirs, which is the mixing the channel
        // split exists to prevent.
        let (transcriber, prompts) =
            Recording::new([("the operator speaks", "en"), ("the far end speaks", "en")]);
        let mut pipeline = TranscriptionPipeline::new(Box::new(transcriber));

        utterance(&mut pipeline, 0.3, 0.0);
        utterance(&mut pipeline, 0.0, 0.3);

        let prompts = prompts.lock().expect("prompts");
        assert_eq!(prompts.len(), 2, "one decode per leg, got {prompts:?}");
        assert_eq!(prompts[0], None, "the first thing said has no prompt");
        assert_eq!(
            prompts[1], None,
            "the far end must not be primed with what the Operator said, got {:?}",
            prompts[1]
        );
    }

    #[test]
    fn a_prompt_in_another_language_is_withdrawn_and_the_chunk_decoded_again() {
        // Measured at CER 100% on the first sentence after a switch: an
        // English prompt drags a Mandarin chunk into English, while the
        // engine still reports what it heard. The disagreement is the
        // evidence, and the cure is to ask again with no prompt.
        let (transcriber, prompts) = Recording::new([
            ("the council met on Tuesday", "en"),
            ("We will discuss the third year's plan", "zh"),
            ("我们今天开会讨论第三季度的预算", "zh"),
        ]);
        let mut pipeline = TranscriptionPipeline::new(Box::new(transcriber));

        utterance(&mut pipeline, 0.3, 0.0);
        let switched = utterance(&mut pipeline, 0.3, 0.0);

        let prompts = prompts.lock().expect("prompts");
        assert_eq!(
            prompts.len(),
            3,
            "the switched chunk must be decoded twice, got {prompts:?}"
        );
        assert_eq!(prompts[1].as_deref(), Some("the council met on Tuesday"));
        assert_eq!(prompts[2], None, "the retry carries no prompt");
        assert!(
            switched.iter().any(|segment| segment.text.contains("预算")),
            "the record keeps the prompt-free decode, got {switched:?}"
        );
    }

    #[test]
    fn a_prompt_in_the_same_language_is_kept() {
        // The other half: within one language the prompt is what keeps a
        // name spelled the same way all meeting, so it must survive.
        let (transcriber, prompts) =
            Recording::new([("Aoife joined the call", "en"), ("Aoife agreed", "en")]);
        let mut pipeline = TranscriptionPipeline::new(Box::new(transcriber));

        utterance(&mut pipeline, 0.3, 0.0);
        utterance(&mut pipeline, 0.3, 0.0);

        let prompts = prompts.lock().expect("prompts");
        assert_eq!(prompts.len(), 2, "no retry when nothing changed language");
        assert_eq!(prompts[1].as_deref(), Some("Aoife joined the call"));
    }

    #[test]
    fn the_two_channels_are_transcribed_separately() {
        let mut pipeline = TranscriptionPipeline::new(Box::new(FakeTranscriber::with([
            "operator speaking",
            "participant replying",
        ])));

        let mut segments = pipeline.push(&block(0.3, 0.3, 4_000));
        segments.extend(pipeline.push(&block(0.0, 0.0, 1_000)));
        segments.extend(pipeline.flush());

        let channels: Vec<AudioChannel> = segments.iter().map(|s| s.channel).collect();
        assert!(
            channels.contains(&AudioChannel::Mic) && channels.contains(&AudioChannel::System),
            "both legs must produce their own segments, got {channels:?}"
        );
    }

    #[test]
    fn the_far_end_heard_twice_is_dropped_from_the_mic() {
        // On speakers the far end leaks into the mic past the canceller and
        // is decoded again, as if the Operator had said it (Q362).
        // Each step is (mic level, system level, ms).
        let mic_text = |answers: [&'static str; 2], steps: &[(f32, f32, u64)]| {
            let mut pipeline = TranscriptionPipeline::new(Box::new(FakeTranscriber::with(answers)));
            let mut segments = Vec::new();
            for &(mic, system, ms) in steps {
                segments.extend(pipeline.push(&block(mic, system, ms)));
            }
            segments.extend(pipeline.flush());
            assert!(
                segments.iter().any(|s| s.channel == AudioChannel::System),
                "the far end itself is always kept"
            );
            segments
                .into_iter()
                .filter(|s| s.channel == AudioChannel::Mic)
                .map(|s| s.text)
                .collect::<Vec<_>>()
        };
        let said = "We ship on Friday.";
        let together = [(0.3, 0.3, 4_000), (0.0, 0.0, 1_500)];
        assert_eq!(mic_text([said, said], &together), Vec::<String>::new());
        assert_eq!(
            mic_text(
                [said, said],
                &[(0.3, 0.3, 4_000), (0.0, 0.3, 3_000), (0.0, 0.0, 1_500)]
            ),
            Vec::<String>::new(),
            "the mic caption waits while the far end is still talking"
        );
        assert_eq!(
            mic_text(["I disagree with that.", said], &together),
            ["I disagree with that."],
            "the Operator talking over the far end is kept"
        );
        let apart = [
            (0.3, 0.0, 4_000),
            (0.0, 0.0, 1_500),
            (0.0, 0.3, 4_000),
            (0.0, 0.0, 1_500),
        ];
        assert_eq!(
            mic_text([said, said], &apart),
            [said],
            "the Operator saying it first, and the far end repeating it, is kept"
        );
    }

    #[test]
    fn words_split_unspaced_scripts_per_character() {
        assert_eq!(
            words("We'll ship 下周, OK?"),
            ["we'll", "ship", "下", "周", "ok"]
        );
    }

    #[test]
    fn a_dropped_block_does_not_pull_later_captions_earlier() {
        // The recorder drops a block when transcription falls behind. The
        // captions after it must still carry their capture time, or
        // diarization credits them to whoever spoke minutes later.
        let mut pipeline = TranscriptionPipeline::new(Box::new(FakeTranscriber::with([
            "before the drop",
            "after the drop",
        ])));
        let at = |ms: u64, mut block: StereoBlock| {
            block.offset = CaptureOffset(ms);
            block
        };

        let mut segments = pipeline.push(&at(0, block(0.3, 0.0, 4_000)));
        segments.extend(pipeline.push(&at(4_000, block(0.0, 0.0, 1_500))));
        // 5.5 s to 15.5 s never arrived.
        segments.extend(pipeline.push(&at(15_500, block(0.3, 0.0, 4_000))));
        segments.extend(pipeline.push(&at(19_500, block(0.0, 0.0, 1_500))));
        segments.extend(pipeline.flush());

        let after = segments
            .iter()
            .find(|segment| segment.text == "after the drop")
            .expect("the second utterance is transcribed");
        assert!(
            (15_000..=15_500).contains(&after.start_ms),
            "it was said at 15.5 s, got {} ms",
            after.start_ms
        );
    }

    #[test]
    fn known_hallucinations_never_reach_the_record() {
        // The record is immutable, so this is the last line of defence
        // before an invention is permanent.
        let mut pipeline = TranscriptionPipeline::new(Box::new(FakeTranscriber::with([
            "Thank you for watching!",
            "Thanks for watching",
        ])));

        let mut segments = pipeline.push(&block(0.3, 0.3, 4_000));
        segments.extend(pipeline.push(&block(0.0, 0.0, 1_000)));
        segments.extend(pipeline.flush());

        assert!(
            segments.is_empty(),
            "hallucinated text must be dropped, got {segments:?}"
        );
    }
}
