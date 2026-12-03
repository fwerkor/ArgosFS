"""Comparable capacity/failure-tolerance classes for disposable benchmark pools."""
from dataclasses import dataclass


@dataclass(frozen=True)
class Case:
    fs: str
    topology: str
    disks: int
    layout: str
    k: int = 0
    m: int = 0

    @property
    def name(self):
        return f"{self.fs}-{self.topology}"


# Every listed layout is an ArgosFS layout. Baselines must match both
# member count and nominal data redundancy; no RAID10-only groups.
LAYOUTS = {
    2: ((2, 0), (1, 1)),
    3: ((3, 0), (2, 1), (1, 2)),
    4: ((4, 0), (3, 1), (2, 2), (1, 3)),
    6: ((6, 0), (5, 1), (4, 2), (3, 3)),
    8: ((8, 0), (7, 1), (6, 2), (5, 3), (4, 4)),
    12: ((12, 0), (11, 1), (10, 2), (9, 3), (8, 4)),
    16: ((16, 0), (14, 2), (13, 3), (12, 4)),
}
GROUPS = {"single": "1 device · no redundancy"}
CASES = {}


def topology_name(k, m):
    n = k + m
    if m == 0:
        return f"stripe{n}"
    if k == 1:
        return f"mirror{n}"
    # Keep existing scenario identifiers stable for historical reports.
    if (k, m) == (3, 1):
        return "parity4"
    if (k, m) == (4, 2):
        return "parity6"
    return f"parity{n}-{m}"


def add(topology, disks, *layouts):
    for fs, layout, *km in layouts:
        case = Case(fs, topology, disks, layout, *km)
        CASES[case.name] = case


def add_layout(k, m):
    n = k + m
    topology = topology_name(k, m)
    redundancy = "no redundancy" if m == 0 else f"tolerate {m} member loss(es)"
    GROUPS[topology] = f"{n} devices · {k}+{m} · {redundancy}"
    add(topology, n, ("argosfs", f"EC {k}+{m}", k, m))
    if m == 0:
        zfs, btrfs, md = "stripe", "raid0", "raid0"
    elif k == 1:
        zfs, md = "mirror", "raid1"
        btrfs = {2: "raid1", 3: "raid1c3", 4: "raid1c4"}[n]
    elif m <= 2:
        zfs = f"raidz{m}"
        btrfs = md = "raid5" if m == 1 else "raid6"
    elif m == 3:
        zfs, btrfs, md = "raidz3", None, None
    else:
        zfs = btrfs = md = None
    if zfs:
        add(topology, n, ("zfs", zfs))
    if btrfs:
        add(topology, n, ("btrfs", btrfs))
    if md:
        add(topology, n, ("ext4-md", md), ("xfs-md", md))


for layouts in LAYOUTS.values():
    for k, m in layouts:
        add_layout(k, m)

# The previous full profile, minus the unsupported four-device two-copy group.
QUICK = ("single", "stripe2", "mirror2", "stripe4", "mirror4",
         "parity4", "parity4-2", "parity6")
SINGLE = ("host-directory", "argosfs-loop-default", "ext4-loop", "xfs-loop",
          "btrfs-loop", "f2fs-loop", "zfs-pool")


def selected(mode):
    groups = QUICK if mode == "quick" else GROUPS
    return [*SINGLE, *(name for name, case in CASES.items() if case.topology in groups)]


def optional(name):
    return name == "zfs-pool" or (name in CASES and CASES[name].fs in
                                  ("zfs", "ext4-md", "xfs-md"))


def group(name):
    return CASES[name].topology if name in CASES else "single"


def baseline(name):
    topology = group(name)
    if topology == "single":
        return "ext4-loop"
    for fs in ("ext4-md", "zfs"):
        candidate = f"{fs}-{topology}"
        if candidate in CASES:
            return candidate
    # No equivalent native baseline for the four-parity layouts.
    return ""
