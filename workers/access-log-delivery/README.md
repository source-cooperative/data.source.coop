# Access log delivery

Copies access log records from the `product_requests` table to each account's prefix in the delivery bucket, once a day ([ADR-024](https://github.com/source-cooperative/architecture/pull/26), "Delivery"). A cron trigger starts a Workflow, which runs `container/deliver.py` in a Container and waits for it to exit.

Accounts read `account={id}/date={YYYY-MM-DD}/{first}-{last}.parquet` through their analytics product. Delivery is at least once, so readers deduplicate on (`request_id`, `seq`).

**CI does not deploy this Worker.** Capture has to be on first; see "Access logs" in the [main README](../../README.md#access-logs).

## Setup

```sh
npx wrangler r2 bucket create access-logs
npx wrangler r2 bucket lifecycle add access-logs expire-13-months "account=" --expire-days 396
npx wrangler secret put CATALOG_TOKEN   # and each secret below
npx wrangler deploy                     # needs Docker
```

| Secret                                    | Value                                                                            |
| ----------------------------------------- | -------------------------------------------------------------------------------- |
| `CATALOG_URI`, `CATALOG_WAREHOUSE`        | From `wrangler basin catalog get access-logs-catalog`                             |
| `CATALOG_TOKEN`                           | API token that can read and write the catalog and its bucket                     |
| `DELIVERY_BUCKET`                         | `access-logs`                                                                    |
| `R2_ENDPOINT`                             | `https://<ACCOUNT_ID>.r2.cloudflarestorage.com`                                  |
| `R2_ACCESS_KEY_ID`, `R2_SECRET_ACCESS_KEY` | R2 token that can read the catalog bucket and write the delivery bucket. Not the read-only one the proxy holds |

The job also drops table rows older than 13 months. The lifecycle rule above does the same for delivered objects.

## When it falls behind

The marker, `_marker.json`, names the last snapshot delivered. A run picks up everything since. If snapshot expiry (30 days) has removed that snapshot, the run rereads the table from the marker's day, which delivers some records twice.

## Not built

- **Deleting an account's logs.** People and organizations can't be deleted yet. When they can, that has to delete the `account={id}/` objects and the account's table rows, and this job has to skip records of accounts that no longer exist.

## Tests

```sh
cd container
uv venv && uv pip install -r requirements.txt -r requirements-test.txt
uv run --no-project python -c "import duckdb; duckdb.sql('INSTALL httpfs')"
uv run --no-project python -m pytest
```

`wrangler dev` builds the image for amd64, where DuckDB crashes under emulation on an ARM Mac.
