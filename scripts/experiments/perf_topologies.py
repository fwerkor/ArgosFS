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


GROUPS = {
    "single": "1 device · no redundancy",
    "stripe2": "2 devices · no redundancy",
    "mirror2": "2 devices · tolerate one loss",
    "stripe4": "4 devices · no redundancy",
    "mirror4": "4 devices · tolerate any three losses",
    "copies4": "4 devices · two copies (placement-dependent tolerance)",
    "parity4": "4 devices · tolerate one loss, 3+1 parity",
    "parity6": "6 devices · tolerate two losses, 4+2 parity",
    "parity4-2": "4 devices · tolerate two losses, 2+2 parity",
}

CASES = {}


def add(topology, disks, *layouts):
    for fs, layout, *km in layouts:
        case = Case(fs, topology, disks, layout, *km)
        CASES[case.name] = case


add("single", 1, ("bcachefs", "replicas=1"))
for n in (2, 4):
    add(f"stripe{n}", n, ("argosfs", f"EC {n}+0", n, 0),
        ("zfs", "stripe"), ("btrfs", "raid0"), ("bcachefs", "replicas=1"),
        ("ext4-md", "raid0"), ("xfs-md", "raid0"))
    add(f"mirror{n}", n, ("argosfs", f"EC 1+{n-1}", 1, n-1),
        ("zfs", "mirror"), ("btrfs", "raid1" if n == 2 else "raid1c4"),
        ("bcachefs", f"replicas={n}"), ("ext4-md", "raid1"), ("xfs-md", "raid1"))
add("copies4", 4, ("zfs", "mirror pairs"), ("btrfs", "raid10"),
    ("bcachefs", "replicas=2"), ("ext4-md", "raid10"), ("xfs-md", "raid10"))
add("parity4", 4, ("argosfs", "EC 3+1", 3, 1), ("zfs", "raidz1"),
    ("btrfs", "raid5"), ("ext4-md", "raid5"), ("xfs-md", "raid5"))
add("parity4-2", 4, ("argosfs", "EC 2+2", 2, 2), ("zfs", "raidz2"),
    ("btrfs", "raid6"), ("ext4-md", "raid6"), ("xfs-md", "raid6"))
add("parity6", 6, ("argosfs", "EC 4+2", 4, 2), ("zfs", "raidz2"),
    ("btrfs", "raid6"), ("ext4-md", "raid6"), ("xfs-md", "raid6"))

QUICK = ("single", "stripe2", "mirror2")
SINGLE = ("host-directory", "argosfs-loop-default", "ext4-loop", "xfs-loop",
          "btrfs-loop", "f2fs-loop", "zfs-pool")


def selected(mode):
    groups = QUICK if mode == "quick" else GROUPS
    return [*SINGLE, *(name for name, case in CASES.items() if case.topology in groups)]


def optional(name):
    return name == "zfs-pool" or (name in CASES and CASES[name].fs in
                                  ("zfs", "bcachefs", "ext4-md", "xfs-md"))


def group(name):
    return CASES[name].topology if name in CASES else "single"


def baseline(name):
    topology = group(name)
    if topology == "single":
        return "ext4-loop"
    # Same protection class, never compare a parity pool against single ext4.
    return f"ext4-md-{topology}"
