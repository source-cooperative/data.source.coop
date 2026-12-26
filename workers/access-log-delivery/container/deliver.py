"""Copies new access log records to each account's prefix (ADR-024).

Reads what Pipelines appended to the `product_requests` Iceberg table since the
last run and writes it to the delivery bucket as
`account={id}/date={YYYY-MM-DD}/{first}-{last}.parquet`, where first and last
are the snapshots the run read. Then drops table rows past retention.

Delivery is at least once: a run that dies before it writes the marker is done
again under other names, so readers deduplicate on (request_id, seq).
"""

import json
import os
import shutil
import tempfile
from dataclasses import dataclass
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from urllib.parse import urlparse

import duckdb
from pyiceberg.catalog import load_catalog
from pyiceberg.expressions import GreaterThanOrEqual, LessThan
from pyiceberg.manifest import ManifestEntryStatus
from pyiceberg.table.snapshots import Operation, ancestors_of

INGEST = "__ingest_ts"  # Added by the Pipelines sink, which partitions by its day.
MARKER = "_marker.json"  # Outside every `account=` prefix, so no reader sees it.
RETENTION_DAYS = 396  # 13 months
# The container has 20 GB of disk, and a batch is on it once as Parquet.
MAX_BATCH_BYTES = 4 * 1024**3


@dataclass
class Batch:
    name: str
    files: list[str]
    # What the marker says once this batch is delivered; None if the next batch
    # covers the same snapshots.
    marker: dict | None


def _chunks(items, size_of):
    """Runs of `items` of at most MAX_BATCH_BYTES each, or of one item."""
    chunk, total = [], 0
    for item in items:
        if chunk and total + size_of(item) > MAX_BATCH_BYTES:
            yield chunk
            chunk, total = [], 0
        chunk.append(item)
        total += size_of(item)
    if chunk:
        yield chunk


def _added(snapshot, io):
    """The data files an append snapshot added."""
    return [
        entry.data_file
        for manifest in snapshot.manifests(io)
        if manifest.added_snapshot_id == snapshot.snapshot_id
        for entry in manifest.fetch_manifest_entry(io)
        if entry.status == ManifestEntryStatus.ADDED
    ]


def _marker_at(snapshot):
    # The ID is text because it doesn't fit a JSON number.
    day = datetime.fromtimestamp(snapshot.timestamp_ms / 1000, timezone.utc).date()
    return {"snapshot_id": str(snapshot.snapshot_id), "day": day.isoformat()}


def plan(table, marker: dict | None) -> list[Batch]:
    """What to deliver after `marker`, oldest first."""
    current = table.current_snapshot()
    if current is None:
        return []
    new, found = [], False
    for snapshot in ancestors_of(current, table.metadata):
        if marker and str(snapshot.snapshot_id) == marker["snapshot_id"]:
            found = True
            break
        new.append(snapshot)
    new.reverse()

    if found:
        # Compaction and deletes rewrite records that an append already added.
        appends = [
            (s, _added(s, table.io))
            for s in new
            if s.summary and s.summary.operation == Operation.APPEND
        ]
        return [
            Batch(
                f"{chunk[0][0].snapshot_id}-{chunk[-1][0].snapshot_id}",
                [f.file_path for _, files in chunk for f in files],
                _marker_at(chunk[-1][0]),
            )
            for chunk in _chunks(
                appends, lambda a: sum(f.file_size_in_bytes for f in a[1])
            )
        ]

    # The first run, or the marker's snapshot has expired. Read the table as it
    # stands, from the marker's day on; some records are delivered twice.
    scan = table.scan(
        **({"row_filter": GreaterThanOrEqual(INGEST, f"{marker['day']}T00:00:00+00:00")} if marker else {})
    )
    files = sorted((t.file for t in scan.plan_files()), key=lambda f: f.file_path)
    chunks = list(_chunks(files, lambda f: f.file_size_in_bytes))
    first = marker["snapshot_id"] if marker else new[0].snapshot_id
    name = f"{first}-{current.snapshot_id}"
    return [
        Batch(
            name if len(chunks) == 1 else f"{name}-{i}",
            [f.file_path for f in chunk],
            _marker_at(current) if i == len(chunks) - 1 else None,
        )
        for i, chunk in enumerate(chunks)
    ]


def connect(work: Path) -> duckdb.DuckDBPyConnection:
    db = duckdb.connect()
    endpoint = urlparse(os.environ["R2_ENDPOINT"])
    db.execute("LOAD httpfs")
    db.execute(
        f"""CREATE SECRET (TYPE s3, KEY_ID {_sql(os.environ["R2_ACCESS_KEY_ID"])},
            SECRET {_sql(os.environ["R2_SECRET_ACCESS_KEY"])}, REGION 'auto', URL_STYLE 'path',
            ENDPOINT {_sql(endpoint.netloc)}, USE_SSL {endpoint.scheme == "https"})"""
    )
    # UTC, so that `date` is the UTC day whether or not `time` carries a zone.
    db.execute("SET TimeZone = 'UTC'; SET preserve_insertion_order = false")
    db.execute(f"SET temp_directory = {_sql(str(work / 'spill'))}")
    return db


def _sql(text: str) -> str:
    return "'" + text.replace("'", "''") + "'"


def deliver(db, batch: Batch, bucket: str, work: Path) -> int:
    """Write one object for each account and day. Returns how many."""
    if not batch.files:
        return 0
    staging = work / "staging"
    shutil.rmtree(staging, ignore_errors=True)
    files = "[" + ", ".join(map(_sql, batch.files)) + "]"
    # Split on disk first: a partitioned write can make several files for one
    # partition, whose names a retry would not repeat.
    db.execute(
        f"""COPY (SELECT * EXCLUDE ({INGEST}), account AS a, "time"::DATE AS d
                  FROM read_parquet({files}, union_by_name = true, hive_partitioning = false))
            TO {_sql(str(staging))} (FORMAT parquet, PARTITION_BY (a, d))"""
    )
    parts = sorted(staging.glob("a=*/d=*"))
    for part in parts:
        account, day = part.parent.name[2:], part.name[2:]
        target = f"s3://{bucket}/account={account}/date={day}/{batch.name}.parquet"
        db.execute(
            f"""COPY (SELECT * FROM read_parquet({_sql(f"{part}/*.parquet")}, hive_partitioning = false))
                TO {_sql(target)} (FORMAT parquet, COMPRESSION zstd)"""
        )
    shutil.rmtree(staging)
    return len(parts)


def read_marker(db, bucket: str) -> dict | None:
    path = _sql(f"s3://{bucket}/{MARKER}")
    # Without a wildcard, glob() answers the path itself, there or not.
    if not db.execute(f"SELECT count(*) FROM glob({_sql(f's3://{bucket}/{MARKER}*')})").fetchone()[0]:
        return None
    return json.loads(db.execute(f"SELECT content FROM read_text({path})").fetchone()[0])


def write_marker(db, bucket: str, marker: dict) -> None:
    db.execute(
        f"""COPY (SELECT {_sql(marker["snapshot_id"])} AS snapshot_id, {_sql(marker["day"])} AS "day")
            TO {_sql(f"s3://{bucket}/{MARKER}")} (FORMAT json)"""
    )


def drop_expired(table, today: date) -> None:
    """Delete whole ingest days past retention, which rewrites no data."""
    # Pipelines has committed since the run began, and a delete against a table
    # that has moved on is refused.
    table.refresh()
    old = LessThan(INGEST, f"{today - timedelta(days=RETENTION_DAYS)}T00:00:00+00:00")
    if any(True for _ in table.scan(row_filter=old).plan_files()):
        table.delete(old)


def run(table, bucket: str, today: date) -> None:
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        db = connect(work)
        for batch in plan(table, read_marker(db, bucket)):
            objects = deliver(db, batch, bucket, work)
            if batch.marker:
                write_marker(db, bucket, batch.marker)
            print(f"delivered {batch.name}: {len(batch.files)} files to {objects} objects", flush=True)
    drop_expired(table, today)


if __name__ == "__main__":
    catalog = load_catalog(
        "r2",
        type="rest",
        uri=os.environ["CATALOG_URI"],
        warehouse=os.environ["CATALOG_WAREHOUSE"],
        token=os.environ["CATALOG_TOKEN"],
    )
    run(
        catalog.load_table(os.environ["CATALOG_TABLE"]),
        os.environ["DELIVERY_BUCKET"],
        datetime.now(timezone.utc).date(),
    )
