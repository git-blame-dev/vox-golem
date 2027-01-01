"""Offline Windows speech diagnostic boundaries, using synthetic private assets."""
import json
from pathlib import Path
from types import SimpleNamespace
import tempfile
import tomllib
import unittest
from unittest.mock import patch

import stage_voice

import runner
import windows_effects as windows
from fixtures import arithmetic_profile
import test_windows_effects


class VoiceSpeechTests(unittest.TestCase):
    def test_requires_offline_diagnostic_and_no_auth(self):
        args = dict(entry='voice-speech', cases=['arithmetic'], windows_manifest=Path('voice.json'))
        windows.validate_options(SimpleNamespace(**args), 'win32')
        for change in (dict(live=True), dict(windows_profile='live-qualified-v1'),
                       dict(offline_evidence=Path('proof')), dict(auth_source_config=Path('auth')),
                       dict(cases=['quick']), dict(wake_phrase='other')):
            with self.assertRaises(ValueError):
                windows.validate_options(SimpleNamespace(**(args | change)), 'win32')
        with self.assertRaises(ValueError):
            windows.validate_options(SimpleNamespace(**args), 'linux')

    def test_voice_manifest_private_config_and_cleanup(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            manifest, value = test_windows_effects.WindowsEffectsTests().staged_bundle(root)
            profile = arithmetic_profile()
            for name in (*windows.VOICE_ASSETS, windows.VOICE_PCM):
                path = root/name
                path.parent.mkdir(exist_ok=True, parents=True)
                path.write_bytes(bytes(64))
                value['files'][name] = windows.file_hash(path)
            meta = dict(byte_count=64, sample_count=16, duration_seconds=0.001,
                        wake_end_sample=4, question_start_sample=8, question_end_sample=16,
                        sha256=value['files'][windows.VOICE_PCM])
            value.update(schema=4, entry='voice-speech-windows', fixture_metadata=meta)
            manifest.write_text(json.dumps(value))
            windows.load_manifest(manifest, profile, 'voice-speech')
            with self.assertRaises(ValueError):
                windows.load_manifest(manifest, profile, 'typed-speech', True)
            run = root/'run'
            run.mkdir()
            owner = windows.WindowsEffects(SimpleNamespace(entry='voice-speech', windows_manifest=manifest,
                                                           _test_win32=True))
            inputs = windows.stage_voice_input(root, run, value, owner.voice_copies)
            self.assertEqual(inputs, {'arithmetic': meta})
            runner.isolated_environment(run, root/'speech.toml', 'http://127.0.0.1:1/responses',
                entry='voice-speech', output_route='windows-diagnostic', base_environment={})
            config = tomllib.loads((run/'config/config.toml').read_text())
            self.assertEqual(config['silence_timeout_ms'], 750)
            self.assertTrue((run/'config'/config['wake_word_model_path']).is_file())
            self.assertTrue((run/'config'/config['silero_vad_model']).is_file())
            self.assertEqual(len(list((run/'config'/config['parakeet_model_dir']).iterdir())), 4)
            self.assertTrue(config['tts']['enabled'])
            self.assertFalse(config['web_enabled'])
            owner.job_started = True
            self.assertFalse(owner.retire_voice_inputs())
            owner.last_cleanup = {'owned_job_retired': True}
            self.assertTrue(owner.retire_voice_inputs())
            self.assertFalse((run/windows.VOICE_PCM).exists())
            self.assertTrue((root/windows.VOICE_PCM).is_file())
            meta['question_end_sample'] = 12
            with self.assertRaises(ValueError):
                windows.stage_voice_input(root, run, value, [])

    def test_only_unique_ordered_events_establish_latency(self):
        events = [dict(stage=name, elapsed_us=1000*i) for i, name in enumerate([
            'source_samples_completed', 'voice_endpoint', 'final_asr_started',
            'final_asr_lock_acquired', 'final_asr_completed', 'generation_dispatched',
            'first_model_text', 'reply_output_activated'])]
        result = runner.stage_breakdown(events, voice=True)
        self.assertEqual(result['fixture_end_to_final_asr_ms'], 4)
        self.assertEqual(result['fixture_end_to_output_activation_ms'], 7)
        self.assertEqual(result['final_asr_to_output_activation_ms'], 3)
        reversed_dispatch = events[:4] + events[5:7] + [events[4], events[-1]]
        self.assertIsNone(runner.stage_breakdown(reversed_dispatch, voice=True)['final_asr_to_dispatch_ms'])
        for invalid in (events[:-1], events + [events[-1]], events[::-1]):
            self.assertIsNone(runner.stage_breakdown(invalid, voice=True)['fixture_end_to_output_activation_ms'])

    def test_stage_preserves_base_and_binds_trimmed_question(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp).resolve()
            manifest, _ = test_windows_effects.WindowsEffectsTests().staged_bundle(root)
            original = manifest.read_bytes()
            for name in windows.VOICE_ASSETS:
                path = root/name
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_bytes(b'model')

            def generate(directory, **kwargs):
                (Path(directory)/'arithmetic.pcm').write_bytes(bytes(64))
                return {'arithmetic': dict(wake_end_sample=4, question_start_sample=8)}

            with patch.object(stage_voice.fixtures, 'generate_fixtures', generate), \
                    patch.object(stage_voice, 'synthetic_question', return_value=b'\x00\x40\x01\x00'):
                meta = stage_voice.stage(manifest)
                with self.assertRaises(FileExistsError):
                    stage_voice.stage(manifest)
            self.assertEqual(manifest.read_bytes(), original)
            self.assertEqual(meta['question_end_sample'], 9)
            self.assertEqual((root/windows.VOICE_PCM).read_bytes(), bytes(32) + b'\x00\x00\x00\x3f')
            self.assertEqual(meta['sha256'], windows.file_hash(root/windows.VOICE_PCM))
            for invalid in (b'', b'x', bytes(16)):
                with self.assertRaises(ValueError):
                    stage_voice.assemble(b'', invalid)
