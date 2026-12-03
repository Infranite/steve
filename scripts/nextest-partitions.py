#!/usr/bin/env python3
"""Prove that nextest's actual lists and reports cover the default suite exactly once.

    python3 scripts/nextest-partitions.py full.json shard-1.json shard-2.json ... \
        --junit junit-1.xml --junit junit-2.xml ...
    python3 scripts/nextest-partitions.py full.json full.json --junit junit.xml
    python3 scripts/nextest-partitions.py --summarize-full full.json [--github-output "$GITHUB_OUTPUT"]
    python3 scripts/nextest-partitions.py --check-shard list.json \
        --expected-binaries B --expected-total T --expected-selected S --shards N [--junit junit.xml]

CI builds each platform's suite once (`rust-build-*`, `cargo nextest archive`) and shards
archive execution across `rust-test-*` runners: the full list comes from `rust-build-*`'s
whole inventory, every shard's archive list must hold the same inventory, and each shard's
JUnit report proves that every test it selected ran once and passed first try. A suite run
whole on one runner passes the full list as its only list, with that run's report.

Inputs are `cargo nextest list --message-format json`, with identical build/profile
options and only `--partition hash:M/N` added for each shard. Where a build put the
binaries is not part of a test's identity. The full list must select every non-ignored
test. Ignored tests remain present but unselected in every list; this preserves the
ordinary CI policy without enabling opt-in integrations.

Test identity is (binary-id, test-name), never the test name alone. We check the
complete inventory as well as selected tests, so a missing binary or an accidentally
filtered baseline cannot make an incomplete partition look complete. No hash algorithm
is duplicated here: nextest remains the authority for assigning tests to partitions.
"""
import argparse
from collections import Counter
import json
import math
from pathlib import Path
import sys
import xml.etree.ElementTree as ET

# Nextest hash partitioning across N shards assigns ~T/N tests per shard (binomial std-dev
# sqrt(T * (N - 1)) / N; e.g. for T=5721, N=4 the mean is ~1,430 and std-dev is ~33, so 50%
# of the per-shard mean is >21 sigma below normal). Any shard selecting fewer than half the
# per-shard mean indicates broken binary enumeration or misconfigured filtering and must fail
# immediately instead of reporting a false green.
MIN_SHARD_SHARE_RATIO = 0.5


class Invalid(ValueError):
    pass


def unique_object(pairs):
    result = {}
    for key, value in pairs:
        if key in result:
            raise Invalid(f"duplicate JSON key: {key}")
        result[key] = value
    return result


def read(path, *, full=False):
    data = json.loads(Path(path).read_text(encoding="utf-8"), object_pairs_hook=unique_object)
    if not isinstance(data, dict) or not isinstance(data.get("rust-suites"), dict):
        raise Invalid(f"{path}: expected nextest full JSON list (rust-suites)")
    suites, cases, selected = {}, {}, set()
    for binary, suite in data["rust-suites"].items():
        if (not isinstance(suite, dict) or suite.get("binary-id") != binary
                or suite.get("status") != "listed" or not isinstance(suite.get("testcases"), dict)):
            raise Invalid(f"{path}: incomplete or inconsistent binary {binary}")
        suites[binary] = tuple(suite.get(key) for key in
                               ("package-name", "binary-name", "kind", "build-platform"))
        for name, case in suite["testcases"].items():
            key = (binary, name)
            if not isinstance(case, dict) or type(case.get("ignored")) is not bool:
                raise Invalid(f"{path}: invalid test metadata for {key}")
            match = case.get("filter-match")
            if not isinstance(match, dict):
                raise Invalid(f"{path}: missing filter-match for {key}")
            ignored = case["ignored"]
            status, reason = match.get("status"), match.get("reason")
            if ignored:
                valid = status == "mismatch" and reason == "ignored"
            else:
                valid = status == "matches" or (
                    not full and status == "mismatch" and reason == "partition")
            if not valid:
                raise Invalid(f"{path}: unexpected filter for {key}: {match}")
            cases[key] = (case.get("kind"), ignored)
            if status == "matches":
                selected.add(key)
    if type(data.get("test-count")) is not int or data["test-count"] != len(cases):
        raise Invalid(f"{path}: test-count does not match the complete inventory")
    return suites, cases, selected


def sample(keys):
    return ", ".join(f"{binary} {name}" for binary, name in sorted(keys)[:5])


def verify_junit(path, expected):
    """Nextest 0.9.151 emits only executed tests, keyed by classname=binary-id."""
    root = ET.parse(path).getroot()
    if root.tag != "testsuites":
        raise Invalid(f"{path}: expected nextest testsuites report")
    seen = set()
    for case in root.iter("testcase"):
        key = (case.get("classname"), case.get("name"))
        if not all(key) or key in seen:
            raise Invalid(f"{path}: missing or duplicate JUnit identity {key}")
        seen.add(key)
        # A skipped case, final failure, or retry history is not a first-try pass.
        if any(child.tag in {"failure", "error", "skipped", "flakyFailure", "flakyError",
                             "rerunFailure", "rerunError"} for child in case.iter()):
            raise Invalid(f"{path}: JUnit case did not pass on its first try: {key}")
    if root.get("tests") != str(len(seen)):
        raise Invalid(f"{path}: JUnit test count does not match its cases")
    if any(root.get(key) != "0" for key in ("failures", "errors", "skipped")):
        raise Invalid(f"{path}: JUnit reports failures, errors or skipped tests")
    if seen != expected:
        raise Invalid(f"{path}: JUnit execution differs from selection: "
                      f"missing={len(expected - seen)}; extra={len(seen - expected)}")


def min_expected_shard_tests(expected_selected, shard_count):
    """Return the minimum selected/executed test count a healthy shard must cover."""
    if type(expected_selected) is not int or expected_selected < 1:
        raise Invalid(f"expected_selected must be a positive integer (got {expected_selected!r})")
    if type(shard_count) is not int or shard_count < 1:
        raise Invalid(f"shard_count must be a positive integer (got {shard_count!r})")
    if shard_count == 1:
        return expected_selected
    return max(1, math.floor((expected_selected / shard_count) * MIN_SHARD_SHARE_RATIO))


def summarize_full(full_path):
    """Validate `full.json` from `rust-build-*` and return its exact inventory counts."""
    suites, cases, expected = read(full_path, full=True)
    if not expected:
        raise Invalid("the full list selects no tests")
    return dict(
        binaries=len(suites),
        total=len(cases),
        ignored=len(cases) - len(expected),
        selected=len(expected),
    )


def write_github_output(output_path, summary):
    with Path(output_path).open("a", encoding="utf-8") as handle:
        handle.write(f"binaries={summary['binaries']}\n")
        handle.write(f"total_tests={summary['total']}\n")
        handle.write(f"selected_tests={summary['selected']}\n")


def verify_shard(
    shard_path,
    *,
    expected_total,
    expected_selected,
    shard_count,
    expected_binaries=None,
    junit_path=None,
):
    """Fail closed inside a single shard if its inventory or executed count drops below expectations."""
    if type(expected_total) is not int or expected_total < 1:
        raise Invalid(f"expected_total must be a positive integer (got {expected_total!r})")
    if expected_binaries is not None and (type(expected_binaries) is not int or expected_binaries < 1):
        raise Invalid(f"expected_binaries must be a positive integer (got {expected_binaries!r})")
    min_expected = min_expected_shard_tests(expected_selected, shard_count)
    if expected_selected > expected_total:
        raise Invalid(
            f"expected_selected ({expected_selected}) cannot exceed expected_total ({expected_total})"
        )

    shard_suites, shard_cases, selected = read(shard_path)
    if expected_binaries is not None and len(shard_suites) != expected_binaries:
        raise Invalid(
            f"{shard_path}: binary count mismatch (got {len(shard_suites)}, expected {expected_binaries})"
        )
    if len(shard_cases) != expected_total:
        raise Invalid(
            f"{shard_path}: full test inventory mismatch "
            f"(got {len(shard_cases)} tests, expected {expected_total} from rust-build)"
        )
    if len(selected) < min_expected:
        raise Invalid(
            f"{shard_path}: shard selected only {len(selected)} tests, below minimum {min_expected} "
            f"(expected_selected={expected_selected}, shards={shard_count}, "
            f"min_ratio={MIN_SHARD_SHARE_RATIO})"
        )
    if len(selected) > expected_selected:
        raise Invalid(
            f"{shard_path}: shard selected {len(selected)} tests, exceeding expected_selected={expected_selected}"
        )

    result = dict(
        binaries=len(shard_suites),
        total=len(shard_cases),
        selected=len(selected),
        min_expected=min_expected,
        expected_total=expected_total,
        expected_selected=expected_selected,
        shards=shard_count,
    )
    if junit_path is not None:
        verify_junit(junit_path, selected)
        result["executed"] = len(selected)
        result["execution"] = "all-selected-passed-first-try"
    return result


def verify(full_path, shard_paths, junit_paths=None):
    if not shard_paths:
        raise Invalid("provide at least one shard list")
    if junit_paths is not None and len(junit_paths) != len(shard_paths):
        raise Invalid("provide one --junit report per shard, in the same order")
    suites, cases, expected = read(full_path, full=True)
    if not expected:
        raise Invalid("the full list selects no tests")
    seen, counts = Counter(), []
    for index, path in enumerate(shard_paths):
        shard_suites, shard_cases, selected = read(path)
        if shard_suites != suites:
            raise Invalid(f"{path}: binary inventory differs from the full list")
        if shard_cases != cases:
            raise Invalid(f"{path}: test inventory or ignored metadata differs from the full list")
        seen.update(selected)
        counts.append(len(selected))
        if junit_paths is not None:
            verify_junit(junit_paths[index], selected)
    missing = expected - seen.keys()
    duplicate = {key for key, count in seen.items() if count != 1}
    if missing or duplicate:
        raise Invalid(f"partition coverage failed: missing={len(missing)} [{sample(missing)}]; "
                      f"duplicated={len(duplicate)} [{sample(duplicate)}]")
    result = dict(coverage="exactly-once", binaries=len(suites), total=len(cases),
                  ignored=len(cases) - len(expected), selected=len(expected), partitions=counts)
    if junit_paths is not None:
        result["execution"] = "all-selected-passed-first-try"
    return result


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("paths", nargs="*", help="full.json followed by shard-1.json shard-2.json ...")
    parser.add_argument("--junit", action="append", help="JUnit report(s): one per shard in shard order")
    parser.add_argument("--summarize-full", metavar="FULL_JSON",
                        help="summarize full.json from rust-build and optionally emit GITHUB_OUTPUT lines")
    parser.add_argument("--github-output", metavar="PATH",
                        help="append binaries/total_tests/selected_tests outputs (used with --summarize-full)")
    parser.add_argument("--check-shard", metavar="SHARD_JSON",
                        help="validate a single shard's list.json (and optional --junit) against rust-build counts")
    parser.add_argument("--expected-binaries", type=int, help="expected binary suite count from rust-build")
    parser.add_argument("--expected-total", type=int, help="expected total test count from rust-build")
    parser.add_argument("--expected-selected", type=int, help="expected selected (non-ignored) test count")
    parser.add_argument("--shards", type=int, help="total shard count for this platform")
    args = parser.parse_args(argv)
    try:
        if args.summarize_full and args.check_shard:
            raise Invalid("--summarize-full and --check-shard are mutually exclusive")
        if args.summarize_full:
            if args.paths or args.junit:
                raise Invalid("--summarize-full does not accept positional paths or --junit")
            result = summarize_full(args.summarize_full)
            if args.github_output:
                write_github_output(args.github_output, result)
        elif args.check_shard:
            if args.paths:
                raise Invalid("--check-shard does not accept positional paths")
            if args.expected_total is None or args.expected_selected is None or args.shards is None:
                raise Invalid("--check-shard requires --expected-total, --expected-selected, and --shards")
            if args.junit and len(args.junit) != 1:
                raise Invalid("--check-shard accepts at most one --junit report")
            result = verify_shard(
                args.check_shard,
                expected_binaries=args.expected_binaries,
                expected_total=args.expected_total,
                expected_selected=args.expected_selected,
                shard_count=args.shards,
                junit_path=args.junit[0] if args.junit else None,
            )
        else:
            if len(args.paths) < 2:
                raise Invalid("provide full.json followed by at least one shard list")
            result = verify(args.paths[0], args.paths[1:], args.junit)
    except (OSError, ValueError, ET.ParseError) as error:
        print(f"nextest partition validation failed: {error}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
