"""Delivery from a real Iceberg table, on a mock S3 server. README.md says how to run it."""

import json
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from uuid import uuid4

import boto3
import deliver
import pyarrow as pa
import pytest
from moto.server import ThreadedMotoServer
from pyiceberg.catalog.sql import SqlCatalog
from pyiceberg.io.pyarrow import _dataframe_to_data_files
from pyiceberg.transforms import DayTransform

SCHEMA = json.loads(
    (Path(__file__).parents[3] / "pipelines/product_requests.schema.json").read_text()
)
TYPES = {
    "string": pa.string(),
    "int32": pa.int32(),
    "int64": pa.int64(),
    "float64": pa.float64(),
    "timestamp": pa.timestamp("us", tz="UTC"),
}
ARROW = pa.schema(
    [(f["name"], TYPES[f["type"]]) for f in SCHEMA["fields"]]
    + [(deliver.INGEST, pa.timestamp("us", tz="UTC"))]
)
NOW = datetime.now(timezone.utc).replace(hour=12, minute=0, second=0, microsecond=0)
TODAY = NOW.date()


@pytest.fixture(scope="module")
def server():
    server = ThreadedMotoServer(port=0)
    server.start()
    host, port = server.get_host_and_port()
    yield f"http://{host}:{port}"
    server.stop()


class World:
    def __init__(self, endpoint, tmp_path):
        self.s3 = boto3.client(
            "s3", endpoint_url=endpoint, region_name="us-east-1",
            aws_access_key_id="k", aws_secret_access_key="s",
        )
        self.bucket = f"delivery-{uuid4()}"
        warehouse = f"catalog-{uuid4()}"
        for bucket in (self.bucket, warehouse):
            self.s3.create_bucket(Bucket=bucket)
        catalog = SqlCatalog(
            "t", uri=f"sqlite:///{tmp_path}/c.db", warehouse=f"s3://{warehouse}",
            **{"s3.endpoint": endpoint, "s3.access-key-id": "k",
               "s3.secret-access-key": "s", "s3.region": "us-east-1"},
        )
        self.catalog = catalog
        catalog.create_namespace("default")
        self.table = catalog.create_table("default.product_requests", schema=ARROW)
        with self.table.update_spec() as spec:
            spec.add_field(deliver.INGEST, DayTransform(), "ingest_day")

    def append(self, *rows, ingest=NOW):
        """One append, as Pipelines makes. A row is (request_id, account, time)."""
        self.table.append(
            pa.Table.from_pylist(
                [
                    {"request_id": r, "seq": 0, "account": a, "product": "p", "method": "GET",
                     "operation": "GetObject", "http_status": 200, "time": t, deliver.INGEST: ingest}
                    for r, a, t in rows
                ],
                schema=ARROW,
            )
        )
        return self.table.current_snapshot().snapshot_id

    def compact(self):
        """Merge every file into one, in one snapshot, as compaction does.

        PyIceberg can't commit the `replace` that a compactor does, so this is
        an `overwrite`: like it, not an append, and it adds a file.
        """
        rows = self.table.scan().to_arrow()
        old = [task.file for task in self.table.scan().plan_files()]
        with self.table.transaction() as tx, tx.update_snapshot().overwrite() as snapshot:
            for file in old:
                snapshot.delete_data_file(file)
            for file in _dataframe_to_data_files(tx.table_metadata, rows, self.table.io):
                snapshot.append_data_file(file)

    def run(self, today=TODAY):
        self.table.refresh()
        deliver.run(self.table, self.bucket, today)

    def keys(self):
        listed = self.s3.list_objects_v2(Bucket=self.bucket).get("Contents", [])
        return [o["Key"] for o in listed if o["Key"] != deliver.MARKER]

    def read(self, key):
        body = self.s3.get_object(Bucket=self.bucket, Key=key)["Body"].read()
        return pa.parquet.read_table(pa.BufferReader(body))

    def delivered(self):
        """Every (account prefix, request_id) delivered, repeats included."""
        return sorted(
            (key.split("/")[0], r) for key in self.keys() for r in self.read(key)["request_id"].to_pylist()
        )


@pytest.fixture
def world(server, tmp_path, monkeypatch):
    monkeypatch.setenv("R2_ENDPOINT", server)
    monkeypatch.setenv("R2_ACCESS_KEY_ID", "k")
    monkeypatch.setenv("R2_SECRET_ACCESS_KEY", "s")
    return World(server, tmp_path)


def test_each_account_gets_its_own_records_by_utc_day(world):
    late = datetime.combine(TODAY, datetime.min.time(), timezone.utc) - timedelta(seconds=1)
    snapshot = world.append(("r1", "alice", NOW), ("r2", "bob", NOW), ("r3", "alice", late))
    world.run()
    assert world.keys() == [
        f"account=alice/date={TODAY - timedelta(days=1)}/{snapshot}-{snapshot}.parquet",
        f"account=alice/date={TODAY}/{snapshot}-{snapshot}.parquet",
        f"account=bob/date={TODAY}/{snapshot}-{snapshot}.parquet",
    ]
    table = world.read(world.keys()[-1])
    assert table["request_id"].to_pylist() == ["r2"]
    assert table.column_names == [f["name"] for f in SCHEMA["fields"]]


def test_a_run_delivers_only_what_is_new(world):
    world.append(("r1", "alice", NOW))
    world.run()
    world.run()
    second = world.append(("r2", "alice", NOW))
    third = world.append(("r3", "alice", NOW))
    world.run()
    assert world.delivered() == [("account=alice", r) for r in ("r1", "r2", "r3")]
    assert any(key.endswith(f"/{second}-{third}.parquet") for key in world.keys())


def test_compaction_neither_repeats_nor_hides_records(world):
    world.append(("r1", "alice", NOW))
    world.run()
    world.append(("r2", "alice", NOW))
    world.compact()
    world.append(("r3", "alice", NOW))
    world.compact()
    assert len(list(world.table.scan().plan_files())) == 1
    world.run()
    assert world.delivered() == [("account=alice", r) for r in ("r1", "r2", "r3")]


def test_an_empty_table_delivers_nothing(world):
    world.run()
    assert world.keys() == []


def test_a_run_that_dies_before_the_marker_loses_nothing(world, monkeypatch):
    world.append(("r1", "alice", NOW))
    world.run()
    world.append(("r2", "alice", NOW))
    with monkeypatch.context() as m:
        m.setattr(deliver, "write_marker", lambda *_: 1 / 0)
        with pytest.raises(ZeroDivisionError):
            world.run()
    before = world.keys()
    world.run()
    # The retry read the same snapshots, so it wrote the same objects.
    assert world.keys() == before
    assert world.delivered() == [("account=alice", "r1"), ("account=alice", "r2")]


def test_an_expired_marker_rereads_from_its_ingest_day(world):
    world.append(("r0", "alice", NOW - timedelta(days=3)), ingest=NOW - timedelta(days=3))
    world.append(("r1", "alice", NOW))
    world.run()
    world.append(("r2", "alice", NOW))
    marker = {"snapshot_id": "1", "day": TODAY.isoformat()}
    deliver.write_marker(deliver.connect(Path("/tmp")), world.bucket, marker)
    world.run()
    # r1 twice, which readers allow for; r0 is from an earlier day; r2 not lost.
    assert [r for _, r in world.delivered()] == ["r0", "r1", "r1", "r2"]
    assert deliver.read_marker(deliver.connect(Path("/tmp")), world.bucket) == deliver._marker_at(
        world.table.current_snapshot()
    )


def test_a_backlog_is_split_and_the_marker_moves_with_it(world, monkeypatch):
    world.append(("r1", "alice", NOW))
    world.run()
    world.append(("r2", "alice", NOW))
    world.append(("r3", "alice", NOW))
    monkeypatch.setattr(deliver, "MAX_BATCH_BYTES", 1)
    written = []
    real = deliver.write_marker
    monkeypatch.setattr(deliver, "write_marker", lambda db, b, m: (written.append(m), real(db, b, m)))
    world.run()
    assert len(written) == 2
    assert [r for _, r in world.delivered()] == ["r1", "r2", "r3"]


def test_rows_past_retention_are_dropped(world):
    old = NOW - timedelta(days=deliver.RETENTION_DAYS + 1)
    world.append(("old", "alice", old), ingest=old)
    kept = NOW - timedelta(days=deliver.RETENTION_DAYS - 1)
    world.append(("kept", "alice", kept), ingest=kept)
    world.run()
    assert world.table.scan().to_arrow()["request_id"].to_pylist() == ["kept"]
    world.append(("new", "alice", NOW))
    world.run()
    assert [r for _, r in world.delivered()] == ["kept", "new", "old"]


def test_expiry_allows_for_commits_made_during_delivery(world):
    """Pipelines commits every few minutes, and a delivery can take longer."""
    old = NOW - timedelta(days=deliver.RETENTION_DAYS + 1)
    world.append(("old", "alice", old), ingest=old)
    loaded_at_start = world.catalog.load_table("default.product_requests")
    world.append(("new", "alice", NOW))
    deliver.drop_expired(loaded_at_start, TODAY)
    world.table.refresh()
    assert world.table.scan().to_arrow()["request_id"].to_pylist() == ["new"]


def test_text_is_quoted_for_sql():
    assert deliver._sql("a'b") == "'a''b'"
