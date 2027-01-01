"""Stage the synthetic Windows offline diagnostic from WSL, without live access."""
import argparse
import base64
import json
from pathlib import Path
import struct
import subprocess
import tempfile

import fixtures
import windows_effects as windows


def synthetic_question(prompt):
    # Shorten the pause between sentences without changing the spoken tokens.
    # Supply data over stdin, never interpolate it into PowerShell source.
    script = """
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Speech
$s = New-Object System.Speech.Synthesis.SpeechSynthesizer
$audio = New-Object System.IO.MemoryStream
try {
    $s.SelectVoice('Microsoft Zira Desktop')
    $s.Rate = 2
    $s.SetOutputToAudioStream($audio, (New-Object System.Speech.AudioFormat.SpeechAudioFormatInfo(16000,16,1)))
    $s.Speak([Console]::In.ReadToEnd())
    [Console]::Write([Convert]::ToBase64String($audio.ToArray()))
} finally {
    $s.Dispose()
    $audio.Dispose()
}
"""
    data = subprocess.run(['powershell.exe', '-NoProfile', '-NonInteractive', '-Command', script],
                          input=prompt.replace('?', ',').encode('ascii'), stdout=subprocess.PIPE,
                          check=True, timeout=30).stdout
    return base64.b64decode(data, validate=True)


def assemble(prefix, question):
    if not question or len(question) % 2 or len(question) > 2 * fixtures.RATE * 60:
        raise ValueError('Invalid synthetic question')
    samples = list(struct.unpack(f'<{len(question)//2}h', question))
    while samples and abs(samples[-1]) < 32:
        samples.pop()
    if not samples or len(prefix) + 4 * len(samples) > 4 * fixtures.RATE * 60:
        raise ValueError('Empty or oversized synthetic fixture')
    return prefix + struct.pack(f'<{len(samples)}f', *(v / 32768 for v in samples))


def stage(manifest):
    profile = fixtures.arithmetic_profile()
    value, _ = windows.load_manifest(manifest, profile, 'typed-speech')
    root = manifest.resolve().parent
    for name in windows.VOICE_ASSETS:
        path = windows.bundle_path(root, name)
        if not path.is_file() or not 0 < path.stat().st_size <= 1024**3:
            raise ValueError('Missing or oversized model')
        value['files'][name] = windows.file_hash(path)
    pcm = root/windows.VOICE_PCM
    output = root/'voice.json'
    if output.exists() or pcm.parent.exists():
        raise FileExistsError('Fresh staging directory required')
    with tempfile.TemporaryDirectory() as temporary:
        meta = fixtures.generate_fixtures(temporary, voice='en-us', speed=175, profile=profile)['arithmetic']
        prefix = (Path(temporary)/pcm.name).read_bytes()[:4*meta['question_start_sample']]
    data = assemble(prefix, synthetic_question(profile.cases['arithmetic']))
    pcm.parent.mkdir()
    with pcm.open('xb') as stream:
        stream.write(data)
    count = len(data)//4
    digest = windows.file_hash(pcm)
    meta.update(byte_count=len(data), sample_count=count, question_end_sample=count,
                duration_seconds=count/fixtures.RATE, sha256=digest)
    value['files'][windows.VOICE_PCM] = digest
    value.update(schema=4, entry='voice-speech-windows', fixture_metadata=meta)
    with output.open('x', encoding='utf-8') as stream:
        json.dump(value, stream, indent=2)
    windows.load_manifest(output, profile, 'voice-speech')
    return meta


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('manifest', type=Path, help='Schema-2 Windows typed speech staging manifest')
    print(json.dumps(stage(parser.parse_args().manifest)))
