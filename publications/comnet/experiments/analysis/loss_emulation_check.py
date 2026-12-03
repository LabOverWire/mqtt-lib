import argparse
import sys
from dataclasses import dataclass
from pathlib import Path

from single_segment_accept import (
    binomial_bound,
    manifest_entries,
    qdisc_counters,
    sections,
)

ROUTER_SIDE_MODES = ("router", "single")
LOSS_QDISC_HANDLE = "10:"
CHANCE_RATE = 0.001


@dataclass(frozen=True)
class LossCheck:
    directory: str
    label: str
    phase: str
    mode: str
    loss: float
    packets: int
    dropped: int

    @property
    def fraction(self):
        return self.dropped / self.packets

    @property
    def bound(self):
        return binomial_bound(self.loss, self.packets)

    @property
    def outside(self):
        return abs(self.fraction - self.loss) > self.bound


@dataclass(frozen=True)
class Unusable:
    directory: str
    label: str
    reason: str


@dataclass(frozen=True)
class Report:
    checks: tuple
    unusable: tuple

    @property
    def outliers(self):
        return tuple(check for check in self.checks if check.outside)

    @property
    def expected_by_chance(self):
        return CHANCE_RATE * len(self.checks)

    def by_directory(self):
        names = sorted({check.directory for check in self.checks})
        return {
            name: tuple(check for check in self.checks if check.directory == name)
            for name in names
        }


def is_router_side_lossy(entry):
    return entry["mode"] in ROUTER_SIDE_MODES and float(entry["loss"]) > 0


def check_run(directory, entry):
    label = entry["label"]
    before = qdisc_counters(
        sections(directory / f"{label}_router_before.txt").get("tc", []),
        LOSS_QDISC_HANDLE,
    )
    after = qdisc_counters(
        sections(directory / f"{label}_router_after.txt").get("tc", []),
        LOSS_QDISC_HANDLE,
    )
    if not (before and after):
        return Unusable(directory.name, label, "router netem counters missing")
    sent = after["pkts"] - before["pkts"]
    dropped = after["dropped"] - before["dropped"]
    if sent < 0 or dropped < 0:
        return Unusable(directory.name, label, "router netem counters went backwards")
    if sent + dropped == 0:
        return Unusable(directory.name, label, "no packets crossed the router netem")
    return LossCheck(
        directory=directory.name,
        label=label,
        phase=entry["phase"],
        mode=entry["mode"],
        loss=float(entry["loss"]) / 100.0,
        packets=sent + dropped,
        dropped=dropped,
    )


def check_directory(directory):
    return [
        check_run(directory, entry)
        for entry in manifest_entries(directory)
        if is_router_side_lossy(entry)
    ]


def check_results(results):
    directories = sorted(
        path
        for path in Path(results).iterdir()
        if path.is_dir() and (path / "manifest.csv").exists()
    )
    outcomes = [
        outcome for directory in directories for outcome in check_directory(directory)
    ]
    return Report(
        checks=tuple(o for o in outcomes if isinstance(o, LossCheck)),
        unusable=tuple(o for o in outcomes if isinstance(o, Unusable)),
    )


def format_report(report):
    checks = report.checks
    lines = [
        f"runs checked: {len(checks)}",
        f"outside 99.9% binomial interval: {len(report.outliers)}",
        f"expected by chance (0.001 x runs): {report.expected_by_chance:.2f}",
        f"runs without usable router counters: {len(report.unusable)}",
        "",
        "per phase directory (checked / outside / modes):",
    ]
    for name, group in report.by_directory().items():
        outside = sum(check.outside for check in group)
        modes = ",".join(sorted({check.mode for check in group}))
        lines.append(f"  {name:22s} {len(group):5d} {outside:3d}  {modes}")
    lines += ["", "outlying runs (configured / measured / bound / packets):"]
    lines += [
        f"  {check.directory}/{check.label}: {check.loss:.4f} / {check.fraction:.6f} / "
        f"±{check.bound:.6f} / {check.packets}"
        for check in report.outliers
    ]
    if report.unusable:
        lines += ["", "unusable runs:"]
        lines += [
            f"  {item.directory}/{item.label}: {item.reason}"
            for item in report.unusable
        ]
    return "\n".join(lines)


def main(argv):
    parser = argparse.ArgumentParser()
    parser.add_argument("--results", required=True, type=Path)
    args = parser.parse_args(argv)
    print(format_report(check_results(args.results)))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
