"""Tests for the Python client: run with `python -m unittest discover -s python/tests` from the repo root."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from vramorama import Client, Memory, ResourceError, Resources, commit_gate_for, format_mib, parse_mib, plan  # noqa: E402
from vramorama import ramcap  # noqa: E402

FAKE = textwrap.dedent("""
    import json, sys
    view = sys.argv[1]
    if view == "leases":
        print(json.dumps({"adapter": "Test GPU", "total_mib": 16000, "used_mib": 9000, "reserved_mib": 0,
                          "available_mib": 6400, "power": {"capped": True, "draw_w": 21, "enforced_limit_w": 15,
                          "default_limit_w": 80}, "leases": [{"id": "ab12", "state": "waiting", "vram_mib": 15000,
                          "owner": "squid", "session": None, "deferred": False, "after": []}]}))
    elif view == "ram":
        print(json.dumps({"memory": {"total_mib": 48000}}))
    else:
        print("not json")
        sys.exit(3)
""")


class SizesTest(unittest.TestCase):
    def test_parse_and_format(self) -> None:
        self.assertEqual(parse_mib("9G"), 9216)
        self.assertEqual(parse_mib("6000M"), 6000)
        self.assertEqual(parse_mib("1.5GiB"), 1536)
        self.assertEqual(parse_mib("512mb"), 512)
        self.assertEqual(parse_mib(300), 300)
        self.assertEqual(format_mib(9216), "9G")
        self.assertEqual(format_mib(6000), "6000M")
        for bad in ("nine", "-1G", True):
            with self.assertRaises(ValueError):
                parse_mib(bad)

    def test_commit_gate_leaves_room_for_the_job(self) -> None:
        memory = Memory(total_mib=48000, available_mib=9000, commit_mib=69000, commit_limit_mib=100000)
        self.assertEqual(commit_gate_for(12000, memory), 80)
        self.assertEqual(commit_gate_for(0, memory), 92)
        self.assertEqual(commit_gate_for(95000, memory), 10)
        self.assertEqual(commit_gate_for(4000, None), 92)


class ClientTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.fake = Path(self.tmp.name) / "fake_vramorama.py"
        self.fake.write_text(FAKE, encoding="utf-8")
        self.home = mock.patch.dict(os.environ, {"VRAMORAMA_HOME": self.tmp.name})
        self.home.start()

    def tearDown(self) -> None:
        self.home.stop()
        self.tmp.cleanup()

    def test_status_reads_queue_power_and_memory(self) -> None:
        status = Client([sys.executable, str(self.fake)]).status()
        self.assertEqual(status["gpu"]["available_for_new_lease_mib"], 6400)
        self.assertTrue(status["gpu"]["power_capped"])
        self.assertEqual(status["queue"][0]["owner"], "squid")
        self.assertTrue(any("power-capped" in b for b in status["blockers"]))
        self.assertEqual(status["errors"], [])
        self.assertEqual(status["ram_reservations"], [])

    def test_bad_output_and_missing_binary(self) -> None:
        with self.assertRaises(Exception) as caught:
            Client([sys.executable, str(self.fake)]).ps()
        self.assertIn("exited 3", str(caught.exception))
        with mock.patch.dict(os.environ, {"VRAMORAMA_EXE": "", "LOCALAPPDATA": self.tmp.name, "PATH": ""}):
            missing = Client()
            self.assertFalse(missing.available)
            self.assertIsNone(missing.status()["gpu"])


class PlanTest(unittest.TestCase):
    def test_cpu_job_reserves_ram_and_skips_the_card(self) -> None:
        p = plan(["python", "gym.py"], Resources(ram="2G", owner="gym"), client=Client([]), python="py")
        self.assertEqual(p.mode, "ramcap")
        self.assertEqual(p.argv[:5], ["py", "-m", "vramorama.ramcap", "--limit", "2G"])
        self.assertIn("--reserve", p.argv)
        self.assertEqual(p.argv[-3:], ["--", "python", "gym.py"])
        self.assertEqual(plan(["x"], Resources(), client=Client([])).mode, "direct")

    def test_gpu_job_queues_with_a_commit_gate_and_registers_ram(self) -> None:
        client = Client(["vramorama.exe"])
        memory = Memory(total_mib=48000, available_mib=9000, commit_mib=69000, commit_limit_mib=100000)
        with mock.patch("vramorama.resources.read_memory", return_value=memory):
            p = plan(["python", "train.py"], Resources(vram="9G", ram="12G", owner="trainer", guard_power=120,
                                                     after=("owner:squid5080-serve",)), client=client, python="py",
                     environ={})
        self.assertEqual(p.mode, "queue")
        self.assertEqual(p.argv[:6], ["vramorama.exe", "run", "--vram", "9G", "--max-commit", "79"])  # 92 - 12288/1000
        self.assertIn("--guard-power", p.argv)
        self.assertIn("owner:squid5080-serve", p.argv)
        split = p.argv.index("--")
        self.assertEqual(p.argv[split + 1:split + 4], ["py", "-m", "vramorama.ramcap"])
        self.assertIn("--register", p.argv)
        self.assertNotIn("--reserve", p.argv)

    def test_gpu_job_without_vramorama_is_refused(self) -> None:
        with self.assertRaises(ResourceError):
            plan(["x"], Resources(vram="4G"), client=Client([]), environ={})

    def test_gpu_job_inside_a_lease_queues_no_nested_lease(self) -> None:
        # A job started by `vramorama run` (VRAMORAMA_LEASE set) asking for the card again would wait on
        # the memory its own parent holds; it runs inside the outer lease instead.
        p = plan(["python", "bench.py"], Resources(vram="9G", ram="1G"), client=Client(["vramorama.exe"]),
                 python="py", environ={"VRAMORAMA_LEASE": "8c1f0a2b"})
        self.assertEqual(p.mode, "inside_lease")
        self.assertNotIn("vramorama.exe", p.argv)
        self.assertIn("--register", p.argv)
        self.assertNotIn("--reserve", p.argv)
        self.assertEqual(p.argv[-3:], ["--", "python", "bench.py"])
        self.assertIn("8c1f0a2b", p.notes[0])
        cpu = plan(["python", "bench.py"], Resources(ram="1G"), client=Client([]), python="py",
                   environ={"VRAMORAMA_LEASE": "8c1f0a2b"})
        self.assertEqual(cpu.mode, "ramcap")


class ReservationTest(unittest.TestCase):
    def test_unused_part_of_a_reservation_blocks_the_next_job(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            # 3000 MiB of headroom either way: 92% of 10000 minus 6200 committed, or 3000 available.
            memory = Memory(total_mib=16000, available_mib=3000, commit_mib=6200, commit_limit_mib=10000)
            first = ramcap.reserve(2048, pid=os.getpid(), directory=directory, read=lambda: memory)
            self.assertIsNotNone(first)
            second = ramcap.reserve(2048, pid=os.getppid(), directory=directory, read=lambda: memory, wait_secs=0)
            self.assertIsNone(second)
            ramcap.update_peak(first, 2048)  # the first job now holds its memory, so it is in the commit
            second = ramcap.reserve(2048, pid=os.getppid(), directory=directory, read=lambda: memory, wait_secs=0)
            self.assertIsNotNone(second)
            dead = directory / "999999.json"
            dead.write_text(json.dumps({"pid": 999999, "limit_mib": 9999, "peak_mib": 0}), encoding="utf-8")
            self.assertEqual(len(ramcap.live_reservations(directory)), 2)
            self.assertFalse(dead.exists())


class RamcapTest(unittest.TestCase):
    def run_cap(self, limit: str, allocate_mib: int, home: str) -> tuple[int, dict]:
        report = Path(home) / "report.json"
        child = f"x = bytearray({allocate_mib} * 1024 * 1024); print(len(x))"
        env = {**os.environ, "VRAMORAMA_HOME": home, "PYTHONPATH": str(Path(__file__).resolve().parents[1])}
        done = subprocess.run([sys.executable, "-m", "vramorama.ramcap", "--limit", limit, "--reserve", "--wait", "5",
                               "--report", str(report), "--", sys.executable, "-c", child],
                              env=env, capture_output=True, text=True, timeout=120)
        return done.returncode, json.loads(report.read_text(encoding="utf-8"))

    def test_job_under_the_cap_runs_and_reports_its_peak(self) -> None:
        with tempfile.TemporaryDirectory() as home:
            code, report = self.run_cap("1G", 64, home)
            self.assertEqual(code, 0)
            self.assertTrue(report["admitted"])
            if os.name == "nt":
                self.assertGreaterEqual(report["peak_mib"], 60)
                self.assertFalse(report["limit_hit"])
            self.assertEqual(list((Path(home) / "ram-reservations").glob("*.json")), [])

    def test_job_over_the_cap_fails_its_allocation(self) -> None:
        with tempfile.TemporaryDirectory() as home:
            code, report = self.run_cap("700M", 1500, home)
            self.assertNotEqual(code, 0)  # the child's allocation fails with MemoryError
            if os.name == "nt":
                # The job's completion port reports the limit; PeakJobMemoryUsed includes the refused request.
                self.assertTrue(report["limit_hit"])


if __name__ == "__main__":
    unittest.main()
