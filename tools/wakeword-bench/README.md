# Reproducible wake-word benchmark

Generate artificial speech, replay it through the production **Hey Jarvis** detector and compare detection policies on a fixed corpus. Use the standard LiveKit WakeWord v2 ONNX model. The phrase, model generation and preprocessing must match the suite.

## Run

From the repository root on Linux, with the project's existing Rust build prerequisites plus Python 3.10+, eSpeak NG 1.52.0 or newer, FFmpeg and GNU coreutils (`sha256sum`) available:

```bash
make test-wakeword-bench
make wakeword-bench WAKE_WORD_MODEL=/absolute/path/to/hey_jarvis.onnx
```

Supply [hey_jarvis.onnx from LiveKit v2.2.0](https://github.com/livekit/livekit-wakeword/releases/tag/v2.2.0) externally. Verify SHA-256 `8b554c50809888ac14f67fa21acc3bd85e58f5678ee4f2be5d0041f9a2e62843`. The benchmark never downloads models, records the microphone, plays sounds or changes the running app.

### Deterministic speech tools in CI

Distribution eSpeak NG 1.51 lacks the required `-D` deterministic mode. Both the
CI test job and manual release test job should provision the same isolated tool
before running tests (FFmpeg remains a distribution prerequisite):

```yaml
- name: Prepare deterministic synthetic speech tools
  run: |
    scripts/prepare-synthetic-speech-tools.sh "$RUNNER_TEMP/synthetic-speech"
    echo "$RUNNER_TEMP/synthetic-speech/bin" >> "$GITHUB_PATH"
```

The script requires existing Bash, CMake, C/C++ compilers, Make, curl, tar and
GNU coreutils; it installs no system packages. It builds the official
[1.52.0 commit](https://github.com/espeak-ng/espeak-ng/commit/4870adfa25b1a32b4361592f1be8a40337c58d6c)
archive with SHA-256
`cd83f84c4e495f281ac14e919aecf2834306ec1ea1b498de8ef6000f3a0f90de`.
Official release assets do not include a Linux CLI binary, so this uses the
upstream CMake build with two jobs, static eSpeak libraries and installed voice
data. Async, MBROLA, Sonic and sound-device output support are disabled for this
file-only fixture tool. Upstream 1.52.0 dependency setup attempts a Sonic fetch
even when disabled; a narrow guard in the temporary source honors that switch.
CMake FetchContent is also disconnected, so configure/build perform no further
downloads. The script verifies the version and identical `-D` WAV output from
two fresh processes. A compatible tool already in the requested prefix is
verified and reused; an incompatible/nonempty prefix is refused. Use a fresh
absolute prefix to rebuild. It does not change the caller's PATH itself.

The shared app-bench synthetic audio fixtures use this same tool requirement.
Tool versions and generated audio fingerprints still belong in benchmark
provenance; installing this CI tool does not establish equivalence with older
corpora or other synthesis builds.

The default artifact directory is ignored by Git: `target/wakeword-bench/validated-v2/`. Choose a new directory when changing the model, scorer, generator, or suite:

```bash
make wakeword-bench \
  WAKE_WORD_MODEL=/absolute/path/to/hey_jarvis.onnx \
  WAKE_BENCH_DIR=target/wakeword-bench/comparison-v2
```

Reusing a completed run verifies its fingerprints and recomputes its report from the frozen traces. It does not silently replace the corpus or rerun inference. Use a fresh artifact directory for an independent rerun. A failed/incomplete scoring run is rejected on reuse; its partial output remains available for investigation.

To exercise reset and framing against a known synthetic positive after generating the corpus, run the following with an external model and a WAV that crosses 0.5. The ordinary unit suite runs without model downloads.

```bash
WAKE_WORD_MODEL=/absolute/path/to/hey_jarvis.onnx \
WAKE_WORD_WAV=target/wakeword-bench/validated-v2/audio/calibration/calibration-voice1-en-us-speed180-positive-isolated-clean.wav \
cargo test --locked -p vox-golem --example wakeword_bench real_v2_reset -- --ignored
```

## Fixed v2 corpus

[`suite.json`](suite.json) defines all phrases, voice settings, splits, perturbations, thresholds and temporal policies before evaluation:

- **280 clip cases:** two voice/speed settings per split, four target texts and six negative texts, each under seven scenarios.
- **Two 120-second negative speech streams:** one per split, built only from that split's negative phrases with 250 ms gaps.
- **Scenarios:** clean audio, quarter gain, seeded white noise at a requested 10 dB SNR, a synthetic 60 ms echo, deliberate clipping, immediate cold-start speech, and a 40 ms shift relative to the inference hop.
- **Labels:** target clips begin their speech at a known sample offset. Their acceptance interval extends through the generated utterance plus 500 ms. A first crossing outside that interval is an off-target activation, not a successful detection.

All clips are generated as mono PCM16 at 16 kHz. Synthesis uses eSpeak NG's `-D` deterministic random mode; variants with breath/noise components are not otherwise guaranteed repeatable. Ordinary clips have two seconds of leading silence and 1.5 seconds trailing silence; cold-start and offset cases override the leading interval. Noise is applied to the generated speech segment, with measured segment SNR recorded after quantization/clipping. The echo is a controlled delayed copy, not a measured room impulse response. The source WAV hashes define the exact evaluated audio; tool and generator fingerprints explain its provenance.

Holdout uses different eSpeak voice variants/speeds and different negative texts. Canonical target phrases necessarily repeat. Voice variants and audio perturbations are correlated synthetic examples, not independent human speakers.

## Replay and policy evaluation

The Cargo example hashes and scores the same in-memory model and WAV bytes. The model consumes non-overlapping 1,280-sample frames (80 ms at 16 kHz) and retains state between them. Each case starts from the state after 25 silent frames. For every case the production buffered runtime also receives 30 ms blocks. Its first detection at threshold 0.5 must match the score trace exactly. A cadence or detection mismatch fails the run.

The evaluator compares the suite's thresholds and one/two/three-consecutive-hit policies. A streak triggers at its **confirming** frame, not the first frame of the streak. Clip metrics use the first crossing, so an early false wake cannot be rescued by a later correct score. Stream events are clustered using the policy's streak, a below-threshold rearm and a two-second cooldown; a sustained high plateau counts once. This is a declared evaluation policy, not a simulation of how long an assistant conversation would keep detection disarmed.

Candidate selection uses calibration only and preserves every baseline-positive case while reducing negative-clip triggers, with no extra off-target first crossings or stream episodes. The selected candidate is then checked on holdout for paired-positive preservation, fewer negative-clip false positives, no extra off-target first crossings and non-worsening stream episodes. Holdout never selects a replacement candidate. **A successful benchmark command means measurement completed; it does not mean any candidate met the acceptance gate.** Check `candidate_accepted` and rejection reasons in the report.

## Artifacts and verification

| Artifact | Contents |
| --- | --- |
| `manifest.json` | Frozen case IDs, labels/sample counts, per-WAV SHA-256, suite/generator/tool provenance |
| `audio/` | Generated synthetic WAV files |
| `scores.jsonl` | Every score and sample position, input lengths, production first-detection parity and runner timings |
| `run-provenance.json` | Model, runner binary/source, lockfile, corpus and trace fingerprints |
| `runner.bin` | Executable snapshot used for this run, verified independently of later builds |
| `report.json` | Machine-readable policy, split/scenario metrics, calibration selection and holdout gate |
| `report.md` | Human-readable policy comparison |

```bash
python3 tools/wakeword-bench/bench.py verify \
  --output target/wakeword-bench/validated-v2
python3 tools/wakeword-bench/bench.py report \
  --output target/wakeword-bench/validated-v2
```

`verify` checks corpus files and labels; `report` additionally checks trace completeness, score cadence, parity and provenance. Changed artifacts fail validation rather than being treated as a comparable result. For a full reproducibility check, independently generate/run into another directory and compare corpus hashes and per-case score traces. Timing values can differ across executions; score equality must be measured rather than assumed across hardware/runtime changes.

```bash
make wakeword-bench \
  WAKE_WORD_MODEL=/absolute/path/to/hey_jarvis.onnx \
  WAKE_BENCH_DIR=target/wakeword-bench/verified-repeat-v2
python3 tools/wakeword-bench/compare_runs.py \
  --left target/wakeword-bench/validated-v2 \
  --right target/wakeword-bench/verified-repeat-v2
```

The comparison verifies both runs before requiring identical corpus bytes, scorer sources, models, scores, sample positions, buffered-detector decisions and policy results. Elapsed wall-clock measurements are excluded. Each executable snapshot is independently fingerprint-verified; native build metadata can make executable bytes differ between builds, so their hashes are reported separately rather than treated as a score-reproducibility failure.

The [legacy results](RESULTS.md) describe the retired v1 model and a different phrase. They are historical context only.

## Interpretation

Report positive detection and negative-clip trigger counts separately, including cold-start and perturbed subgroups. Onset latency is measured from the beginning of the synthesized utterance, **not** from the end of the wake phrase. The runner's elapsed time includes offline inference, model setup and parity checking, so it is not microphone-to-UI latency.

The negative streams deliberately repeat confusing phrases. Their reported events/hour describe only those synthetic streams; four total minutes cannot establish everyday false-wake rates. These tests bypass hardware capture, the app's device-rate resampler and UI transport. They provide a repeatable regression/tuning baseline, not proof of real-room or universal voice accuracy. Holdout becomes development data once used to guide further changes; version a new untouched holdout for later claims.
