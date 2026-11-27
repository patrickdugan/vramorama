# vramorama for Python

A standard-library client for gyms, trainers and agent apps that share one workstation:

- **GPU queue**: a job that needs the card runs as a `vramorama run --vram SIZE` lease (first come first
  served, backfill, `--after`, power-cap, spill and commit checks), with optional `--guard-power`,
  `--guard-idle`, `--restart`, `--detach`.
- **RAM**: `python -m vramorama.ramcap` runs a job under a hard cap (Windows Job Object memory limit
  for the whole process tree; RLIMIT_AS elsewhere) at a chosen priority, after waiting for room in a
  shared set of RAM reservations, so two gyms cannot both be admitted into the same free memory.
  A GPU lease's commit gate is set so the job is admitted only while its RAM still fits.
- **Status**: the card, the lease queue, power cap, commit charge and RAM reservations as one dictionary.

```bash
pip install "vramorama @ git+https://github.com/patrickdugan/vramorama#subdirectory=python"
python -m vramorama status
python -m vramorama run --ram 4G --owner my-gym -- python -m my_gym evaluate        # CPU gym
python -m vramorama run --vram 9G --ram 12G --owner trainer --guard-power 120 -- python train.py
python -m vramorama plan --vram 9G --ram 12G -- python train.py                     # print the argv only
python -m vramorama.ramcap --limit 6G --reserve --wait 600 --report cap.json -- python job.py
```

```python
from vramorama import Client, Resources, plan, run

Client().status()                      # gpu, queue, memory, ram_reservations, blockers
result = run(["python", "-m", "my_gym"], Resources(ram="4G", owner="my-gym"), timeout=3600)
p = plan(["python", "train.py"], Resources(vram="9G", ram="12G", owner="trainer", detach=True, out="train.log"))
```

`ramcap` exits with the job's status, or 75 when `--wait` passed without room. Its `--report` file
holds the limit, the peak (on Windows `PeakJobMemoryUsed`, which includes an allocation the limit
refused), seconds waited and run, and `limit_hit` (from the job's completion port on Windows).

Reservations live in `~/.vramorama/ram-reservations` (`VRAMORAMA_HOME` overrides), one file per
running job with its limit and its peak so far; admission counts each job's unused remainder (limit
minus peak) plus the system commit charge against `--gate` percent (default 92) of the commit limit
on Windows, or against MemAvailable elsewhere. Files of dead processes are ignored and removed.

Tests: `python -m unittest discover -s python/tests` from the repository root.
