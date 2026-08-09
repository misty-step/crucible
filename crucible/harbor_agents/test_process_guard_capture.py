from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest

from .process_guard import CAPTURE_FAILURE_CODE, MAX_CAPTURE_BYTES


ROOT = Path(__file__).resolve().parent
GUARD = ROOT / "process_guard.py"


class ProcessGuardCaptureTests(unittest.TestCase):
    def test_noisy_child_is_capped_and_process_group_is_cleaned(self):
        limit = 4096
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            marker = root / "child-survived"
            child_code = f"import time; time.sleep(2); open({str(marker)!r}, 'w').write('survived')"
            producer = (
                "import subprocess, sys, time; "
                f"subprocess.Popen([{sys.executable!r}, '-c', {child_code!r}], start_new_session=True); "
                f"sys.stdout.write('o' * {limit // 2}); sys.stderr.write('e' * {limit}); "
                "sys.stdout.flush(); sys.stderr.flush(); time.sleep(2)"
            )
            transcript = root / "transcript.jsonl"
            attestation = root / "attestation.json"
            command = [
                sys.executable,
                str(GUARD),
                "--adapter",
                "fake",
                "--transcript",
                str(transcript),
                "--attestation",
                str(attestation),
                "--composition",
                "controlled_raw",
                "--expected-base-url",
                "http://mint-gateway:4949/proxy/https/openrouter.ai/api/v1",
                "--provider-route",
                "openrouter/openai/ok",
                "--reasoning-level",
                "high",
                "--version",
                "fake",
                "--turn-limit",
                "12",
                "--timeout-seconds",
                "5",
                "--max-capture-bytes",
                str(limit),
                "--tool-manifest-digest",
                "digest",
                "--config-digest",
                "digest",
                "--expected-identity",
                "openrouter/openai/ok",
                "--",
                sys.executable,
                "-c",
                producer,
            ]
            result = subprocess.run(
                command,
                env={
                    **os.environ,
                    "OPENROUTER_BASE_URL": "http://mint-gateway:4949/proxy/https/openrouter.ai/api/v1",
                    "OPENROUTER_API_KEY": "__mint.openrouter.default__",
                },
                text=True,
                capture_output=True,
                check=False,
                timeout=5,
            )
            record = json.loads(attestation.read_text())
            captured = transcript.read_bytes()

            self.assertEqual(result.returncode, 125)
            self.assertEqual(record["reason"], CAPTURE_FAILURE_CODE)
            self.assertEqual(record["failure_code"], CAPTURE_FAILURE_CODE)
            self.assertEqual(record["capture_limit_bytes"], limit)
            self.assertEqual(record["captured_stream_bytes"], limit)
            self.assertEqual(record["transcript_bytes"], limit)
            self.assertTrue(record["capture_overflow"])
            self.assertEqual(len(captured), limit)
            self.assertLessEqual(len(result.stdout.encode()), limit)
            self.assertEqual(record["transcript_path"], str(transcript))
            self.assertEqual(record["attestation_path"], str(attestation))
            self.assertLessEqual(len(record["diagnostic"].encode()), MAX_CAPTURE_BYTES)
            time.sleep(0.2)
            self.assertFalse(marker.exists(), "capture overflow must kill the process group")


if __name__ == "__main__":
    unittest.main()
