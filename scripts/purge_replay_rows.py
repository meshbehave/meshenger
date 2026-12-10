#!/usr/bin/env python3
"""One-off cleanup of rows meshenger logged before it learned to ignore firmware replays.

Usage: purge_replay_rows.py DB_PATH [--apply]
       purge_replay_rows.py --self-test

Default is a dry run that prints counts and writes nothing. --apply deletes inside a
single transaction and rolls back if any safety check fails. Never VACUUMs.

Category A: packets the firmware synthesised from its satellite databases after a config
handshake (see src/bot/replay.rs). Their id is a hash of (from, last_heard, kind), so the
hash is inverted to recover last_heard and checked against the row's timestamp.
Category B: 'nodeinfo' rows without a mesh packet id, one per FromRadio.node_info frame.
"""

import argparse
import sqlite3
import sys
import tempfile
import unittest
from collections import Counter
from pathlib import Path

MASK = 0xFFFFFFFF
MULTIPLIER = 2654435761
MULTIPLIER_INVERSE = pow(MULTIPLIER, -1, 1 << 32)

BURST_MIN_ROWS = 100
MAX_LAST_HEARD_AGE = 30 * 86400
BOOT_RELATIVE_LIMIT = 3_000_000

# packet_type values meshenger writes (src/bot/incoming.rs); node status has no type of its
# own and is logged as 'other'.
KINDS_BY_PACKET_TYPE = {
    "position": (3,),
    "telemetry": (2, 3),
    "other": (36,),
}
CONFIG_DUMP_PACKET_TYPE = "nodeinfo"


def make_replay_packet_id(from_node, last_heard, kind):
    h = from_node & MASK
    h = (h * MULTIPLIER + last_heard) & MASK
    h = (h * MULTIPLIER + kind) & MASK
    return 1 if h == 0 else h


def recover_last_heard(packet_id, from_node, kind):
    """Inverse of make_replay_packet_id. Id 1 is also what a zero hash maps to."""
    candidates = {packet_id}
    if packet_id == 1:
        candidates.add(0)
    return [
        (((h - kind) * MULTIPLIER_INVERSE) - from_node * MULTIPLIER) & MASK
        for h in candidates
    ]


def is_replay_row(packet_type, packet_id, from_node, timestamp):
    """True when the id hashes from a last_heard consistent with the arrival time."""
    for kind in KINDS_BY_PACKET_TYPE.get(packet_type, ()):
        for last_heard in recover_last_heard(packet_id, from_node, kind):
            if 0 <= timestamp - last_heard <= MAX_LAST_HEARD_AGE:
                return True
            if last_heard < BOOT_RELATIVE_LIMIT:
                return True
    return False


def month_of(conn, timestamp):
    return conn.execute("SELECT strftime('%Y-%m', ?, 'unixepoch')", (timestamp,)).fetchone()[0]


def burst_minutes(conn):
    rows = conn.execute(
        "SELECT timestamp / 60 FROM packets GROUP BY timestamp / 60 HAVING COUNT(*) >= ?",
        (BURST_MIN_ROWS,),
    )
    return {minute for (minute,) in rows}


class Plan:
    def __init__(self):
        self.replay_ids = []
        self.config_dump_ids = []
        self.by_category = Counter()
        self.by_month = Counter()
        self.minutes = set()
        self.false_match_estimate = Counter()

    @property
    def delete_ids(self):
        return self.replay_ids + self.config_dump_ids


def build_plan(conn):
    plan = Plan()
    bursts = burst_minutes(conn)
    placeholders = ",".join("?" for _ in KINDS_BY_PACKET_TYPE)
    candidates = conn.execute(
        "SELECT id, timestamp, from_node, mesh_packet_id, packet_type, rssi IS NULL "
        "FROM packets WHERE direction = 'in' AND mesh_packet_id IS NOT NULL "
        f"AND packet_type IN ({placeholders})",
        tuple(KINDS_BY_PACKET_TYPE),
    )
    for row_id, timestamp, from_node, packet_id, packet_type, rssi_absent in candidates:
        minute = timestamp // 60
        if minute not in bursts:
            continue
        if not is_replay_row(packet_type, packet_id & MASK, from_node & MASK, timestamp):
            continue
        if not rssi_absent:
            plan.false_match_estimate[packet_type] += 1
            continue
        plan.replay_ids.append(row_id)
        plan.by_category[f"replay/{packet_type}"] += 1
        plan.by_month[month_of(conn, timestamp)] += 1
        plan.minutes.add(minute)

    config_dump = conn.execute(
        "SELECT id, timestamp FROM packets WHERE packet_type = ? AND mesh_packet_id IS NULL",
        (CONFIG_DUMP_PACKET_TYPE,),
    )
    for row_id, timestamp in config_dump:
        plan.config_dump_ids.append(row_id)
        plan.by_category["config-dump/nodeinfo"] += 1
        plan.by_month[month_of(conn, timestamp)] += 1
    return plan


def stage_ids(conn, ids):
    conn.execute("CREATE TEMP TABLE IF NOT EXISTS purge_ids (id INTEGER PRIMARY KEY)")
    conn.execute("DELETE FROM purge_ids")
    conn.executemany("INSERT INTO purge_ids (id) VALUES (?)", ((i,) for i in ids))


def count_references(conn):
    queries = {
        "traceroute_sessions.request_packet_id":
            "SELECT COUNT(*) FROM traceroute_sessions WHERE request_packet_id IN (SELECT id FROM purge_ids)",
        "traceroute_sessions.response_packet_id":
            "SELECT COUNT(*) FROM traceroute_sessions WHERE response_packet_id IN (SELECT id FROM purge_ids)",
        "traceroute_session_hops.packet_id_ref":
            "SELECT COUNT(*) FROM traceroute_session_hops WHERE packet_id_ref IN (SELECT id FROM purge_ids)",
    }
    return {name: conn.execute(sql).fetchone()[0] for name, sql in queries.items()}


def type_counts(conn):
    return dict(conn.execute("SELECT packet_type, COUNT(*) FROM packets GROUP BY packet_type"))


def print_plan(plan):
    print("rows to delete by category:")
    for name, count in sorted(plan.by_category.items()):
        print(f"  {name}: {count}")
    print(f"  total: {len(plan.delete_ids)}")
    print("rows to delete by month:")
    for month, count in sorted(plan.by_month.items()):
        print(f"  {month}: {count}")
    print(f"burst minutes affected: {len(plan.minutes)}")
    estimate = sum(plan.false_match_estimate.values())
    print(
        "expected false-match estimate (hash matches among rows WITH rssi in burst minutes, "
        f"never deleted): {estimate} {dict(plan.false_match_estimate)}"
    )


def run(db_path, apply):
    conn = sqlite3.connect(db_path, isolation_level=None)
    conn.execute("PRAGMA foreign_keys=ON")
    before = type_counts(conn)
    plan = build_plan(conn)
    print_plan(plan)

    stage_ids(conn, plan.delete_ids)
    references = count_references(conn)
    print(f"references into rows to delete: {references}")
    if any(references.values()):
        print("ABORT: rows to delete are referenced", file=sys.stderr)
        return 1
    integrity = conn.execute("PRAGMA integrity_check").fetchall()
    print(f"integrity_check before: {integrity}")
    if integrity != [("ok",)]:
        print("ABORT: integrity_check failed", file=sys.stderr)
        return 1

    expected = Counter(before)
    for row_id_type, count in count_by_type(conn, "purge_ids").items():
        expected[row_id_type] -= count
    print(f"predicted packet_type counts after: {dict(sorted(expected.items()))}")

    if not apply:
        print("dry run: nothing written (pass --apply to delete)")
        return 0

    conn.execute("BEGIN IMMEDIATE")
    try:
        # Deleting a parent row scans each child column without an index; the sessions table
        # has none on its packet references, which makes the delete quadratic. The indexes
        # exist only inside this transaction.
        for column in ("request_packet_id", "response_packet_id"):
            conn.execute(f"CREATE INDEX purge_tmp_{column} ON traceroute_sessions ({column})")
        conn.execute("DELETE FROM packets WHERE id IN (SELECT id FROM purge_ids)")
        for column in ("request_packet_id", "response_packet_id"):
            conn.execute(f"DROP INDEX purge_tmp_{column}")
        violations = conn.execute("PRAGMA foreign_key_check").fetchall()
        if violations:
            raise RuntimeError(f"foreign_key_check reported {len(violations)} violations")
        after = type_counts(conn)
        if after != {k: v for k, v in expected.items() if v}:
            raise RuntimeError(f"row counts {after} differ from prediction")
    except Exception as err:
        conn.execute("ROLLBACK")
        print(f"ABORT, rolled back: {err}", file=sys.stderr)
        return 1
    conn.execute("COMMIT")
    integrity = conn.execute("PRAGMA integrity_check").fetchall()
    print(f"deleted {len(plan.delete_ids)} rows; integrity_check after: {integrity}")
    print(f"packet_type counts after: {dict(sorted(type_counts(conn).items()))}")
    return 0 if integrity == [("ok",)] else 1


def count_by_type(conn, staged_table):
    return dict(
        conn.execute(
            f"SELECT packet_type, COUNT(*) FROM packets WHERE id IN (SELECT id FROM {staged_table}) "
            "GROUP BY packet_type"
        )
    )


class HashInversion(unittest.TestCase):
    # Vectors shared with packet_id_matches_firmware_formula in src/bot/tests.rs.
    VECTORS = [
        (0, 0, 3, 3),
        (1, 0, 0, (MULTIPLIER * MULTIPLIER) & MASK),
        (0x12345678, 1_700_000_000, 3, 1_434_387_579),
        (MASK, MASK, 36, 1_642_183_186),
    ]

    def test_forward_vectors(self):
        for from_node, last_heard, kind, expected in self.VECTORS:
            self.assertEqual(make_replay_packet_id(from_node, last_heard, kind), expected)

    def test_zero_hash_maps_to_one(self):
        self.assertEqual(make_replay_packet_id(0, 0, 0), 1)

    def test_inverse_multiplier(self):
        self.assertEqual((MULTIPLIER * MULTIPLIER_INVERSE) & MASK, 1)

    def test_inversion_round_trips(self):
        for from_node, last_heard, kind, expected in self.VECTORS:
            if expected == 1:
                continue
            self.assertIn(last_heard, recover_last_heard(expected, from_node, kind))

    def test_id_one_also_recovers_zero_hash_preimage(self):
        self.assertIn(0, recover_last_heard(1, 0, 0))

    def test_age_window_and_boot_relative(self):
        ts = 1_800_000_000
        node = 0xABCDEF01
        fresh = make_replay_packet_id(node, ts - 100, 3)
        self.assertTrue(is_replay_row("position", fresh, node, ts))
        too_old = make_replay_packet_id(node, ts - MAX_LAST_HEARD_AGE - 1, 3)
        self.assertFalse(is_replay_row("position", too_old, node, ts))
        future = make_replay_packet_id(node, ts + 1, 3)
        self.assertFalse(is_replay_row("position", future, node, ts))
        boot = make_replay_packet_id(node, 12345, 36)
        self.assertTrue(is_replay_row("other", boot, node, ts))

    def test_kind_must_match_packet_type(self):
        ts = 1_800_000_000
        node = 7
        position_id = make_replay_packet_id(node, ts - 5, 3)
        self.assertFalse(is_replay_row("other", position_id, node, ts))
        device = make_replay_packet_id(node, ts - 5, 2)
        self.assertTrue(is_replay_row("telemetry", device, node, ts))
        self.assertFalse(is_replay_row("position", device, node, ts))


class EndToEnd(unittest.TestCase):
    SCHEMA = """
        CREATE TABLE packets (
            id INTEGER PRIMARY KEY AUTOINCREMENT, timestamp INTEGER NOT NULL,
            from_node INTEGER NOT NULL, to_node INTEGER, channel INTEGER NOT NULL,
            text TEXT NOT NULL, direction TEXT NOT NULL, via_mqtt INTEGER NOT NULL DEFAULT 0,
            rssi INTEGER, snr REAL, hop_count INTEGER, hop_start INTEGER,
            mesh_packet_id INTEGER, packet_type TEXT NOT NULL DEFAULT 'text');
        CREATE TABLE traceroute_sessions (
            id INTEGER PRIMARY KEY AUTOINCREMENT, request_packet_id INTEGER,
            response_packet_id INTEGER,
            FOREIGN KEY(request_packet_id) REFERENCES packets(id) ON DELETE SET NULL,
            FOREIGN KEY(response_packet_id) REFERENCES packets(id) ON DELETE SET NULL);
        CREATE TABLE traceroute_session_hops (
            id INTEGER PRIMARY KEY AUTOINCREMENT, session_id INTEGER, packet_id_ref INTEGER,
            FOREIGN KEY(packet_id_ref) REFERENCES packets(id) ON DELETE SET NULL);
    """
    NOW = 1_800_000_000

    def make_db(self, with_reference=False):
        path = Path(tempfile.mkdtemp()) / "t.db"
        conn = sqlite3.connect(path)
        conn.executescript(self.SCHEMA)
        insert = (
            "INSERT INTO packets (timestamp, from_node, channel, text, direction, rssi, "
            "mesh_packet_id, packet_type) VALUES (?, ?, 0, '', ?, ?, ?, ?)"
        )
        for node in range(100):
            ts = self.NOW + node % 5
            conn.execute(insert, (ts, node + 10, "in", None,
                                  make_replay_packet_id(node + 10, ts - 60, 3), "position"))
        # genuine copy in the same burst: has rssi, random id
        conn.execute(insert, (self.NOW, 500, "in", -80, 123456789, "position"))
        # outside a burst: kept even though it hashes like a replay
        quiet = self.NOW + 3600
        conn.execute(insert, (quiet, 11, "in", None, make_replay_packet_id(11, quiet - 5, 3), "position"))
        for _ in range(3):
            conn.execute(insert, (self.NOW, 20, "in", None, None, "nodeinfo"))
        conn.execute(insert, (self.NOW, 20, "in", -70, 99, "nodeinfo"))
        if with_reference:
            conn.execute("INSERT INTO traceroute_sessions (request_packet_id) VALUES (1)")
        conn.commit()
        conn.close()
        return path

    def total(self, path):
        conn = sqlite3.connect(path)
        try:
            return conn.execute("SELECT COUNT(*) FROM packets").fetchone()[0]
        finally:
            conn.close()

    def test_dry_run_changes_nothing(self):
        path = self.make_db()
        self.assertEqual(run(str(path), apply=False), 0)
        self.assertEqual(self.total(path), 106)

    def test_apply_deletes_replays_and_config_dump_only(self):
        path = self.make_db()
        self.assertEqual(run(str(path), apply=True), 0)
        self.assertEqual(self.total(path), 3)

    def test_referenced_row_aborts_without_change(self):
        path = self.make_db(with_reference=True)
        self.assertEqual(run(str(path), apply=True), 1)
        self.assertEqual(self.total(path), 106)


def self_test():
    suite = unittest.defaultTestLoader.loadTestsFromModule(sys.modules[__name__])
    result = unittest.TextTestRunner(verbosity=1).run(suite)
    return 0 if result.wasSuccessful() else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("db_path", nargs="?")
    parser.add_argument("--apply", action="store_true", help="delete (default is a dry run)")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.db_path:
        parser.error("DB_PATH is required")
    return run(args.db_path, args.apply)


if __name__ == "__main__":
    sys.exit(main())
