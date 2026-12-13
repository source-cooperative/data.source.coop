#!/usr/bin/env python3
"""Apply monitoring/monitors.json to Cloudflare's alerting API (ADR-015).

    python3 monitoring/apply.py apply        # create, update and prune; idempotent
    python3 monitoring/apply.py plan         # print what apply would do
    python3 monitoring/apply.py export NAME  # print a dashboard-made policy as a monitors.json entry

Policies whose name starts with PREFIX belong to this file: apply creates the
missing ones, updates those that differ from the file, leaves matching ones
alone and deletes those no longer listed.
Anything else on the account, such as the auto-created budget alert, is left
alone.

A policy may carry an "issues_automation" ({"service", "after_occurrences"}).
Workers Issues only notifies through an automation that points at a policy, so
without one a workers_observability_real_time_issue policy never fires. Those
automations are reconciled by name the same way, after the policies.

Env: CLOUDFLARE_API_TOKEN (needs Account > Notifications > Edit), CLOUDFLARE_ACCOUNT_ID,
ALERTS_SLACK_WEBHOOK_URL (every policy), ALERTS_EMAIL (comma-separated,
added to "page" policies; optional).
"""

import json
import os
import sys
import urllib.error
import urllib.request
from pathlib import Path

PREFIX = "data-proxy: "
# The account's one Slack destination, also used by the budget alert.
WEBHOOK_NAME = "#devops (Slack)"
SEVERITIES = ("page", "notify")
# Cloudflare's per-account cap on SQL Monitors (API error 17204). Monitors made
# in the dashboard count toward it too.
MAX_SQL_MONITORS = 5
# Fields a policy is defined by; everything else the API returns (id,
# mechanisms, timestamps) is derived or account state.
POLICY_FIELDS = ("name", "alert_type", "description", "enabled", "alert_interval", "filters")
DEFINITIONS = Path(__file__).with_name("monitors.json")


def load_definitions(path=DEFINITIONS):
    policies = json.loads(path.read_text())["policies"]
    names = [p.get("name") for p in policies]
    for p in policies:
        if not isinstance(p.get("name"), str) or not p["name"].startswith(PREFIX):
            raise SystemExit(f"{p.get('name')!r}: policy names must start with {PREFIX!r}")
        if p.get("severity") not in SEVERITIES:
            raise SystemExit(f"{p['name']!r}: severity must be one of {SEVERITIES}")
    if len(names) != len(set(names)):
        raise SystemExit("policy names must be unique")
    sql_monitors = sum(p.get("alert_type") == "custom_analytics" for p in policies)
    if sql_monitors > MAX_SQL_MONITORS:
        raise SystemExit(f"{sql_monitors} custom_analytics policies; Cloudflare allows {MAX_SQL_MONITORS} per account")
    return policies


def comparable(policy, fields):
    """`fields` of a policy, normalised so a request body and the API's copy compare equal.

    Filter values and mechanism ids are sorted, and empty ones dropped, because
    their order and empty defaults carry no meaning. Anything else the API adds
    (ids, timestamps, mechanism names) is ignored.
    """
    out = {}
    for field in fields:
        value = policy.get(field)
        if field == "filters":
            value = {k: sorted(v) if isinstance(v, list) else v for k, v in (value or {}).items() if v}
        elif field == "mechanisms":
            value = {k: sorted(m["id"] for m in v) for k, v in (value or {}).items() if v}
        elif field == "description":
            value = value or ""
        out[field] = value
    return out


def plan(bodies, existing):
    """Actions that bring `existing` (name -> API policy, ours only) in line with `bodies` (name -> request body).

    Only the fields a body sets are compared, so a default the API fills in
    (such as alert_interval) never reads as drift. A difference the comparison
    can't explain is an update: the cost of a wrong guess is a rewrite, never a
    skipped change.
    """
    actions = []
    for name, body in bodies.items():
        current = existing.get(name)
        if current is None:
            actions.append(("create", name, None))
        elif comparable(body, body) == comparable(current, body):
            actions.append(("unchanged", name, current["id"]))
        else:
            actions.append(("update", name, current["id"]))
    actions += [("delete", name, p["id"]) for name, p in sorted(existing.items()) if name not in bodies]
    return actions


def body_for(definition, webhook_id, emails):
    body = {k: definition[k] for k in POLICY_FIELDS if k in definition}
    body.setdefault("enabled", True)
    mechanisms = {"webhooks": [{"id": webhook_id}]}
    if definition["severity"] == "page" and emails:
        mechanisms["email"] = [{"id": e} for e in emails]
    body["mechanisms"] = mechanisms
    return body


def automation_body(definition, policy_id):
    a = definition["issues_automation"]
    return {
        "name": definition["name"],
        "policyId": policy_id,
        "service": a["service"],
        "afterOccurrences": a.get("after_occurrences", 1),
        "enabled": True,
    }


def plan_automations(bodies, existing):
    """Like `plan`, for automations: `bodies` and `existing` are name -> request body / API automation."""
    actions = []
    for name, body in bodies.items():
        cur = existing.get(name)
        if cur is None:
            actions.append(("create", name, None))
        elif (cur["ansPolicyId"], cur["service"], cur["threshold"], cur["enabled"]) == (
            body["policyId"], body["service"], body["afterOccurrences"], body["enabled"]
        ):
            actions.append(("unchanged", name, cur["id"]))
        else:
            actions.append(("update", name, cur["id"]))
    actions += [("delete", name, a["id"]) for name, a in sorted(existing.items()) if name not in bodies]
    return actions


class Cloudflare:
    def __init__(self, token, account_id):
        self.token = token
        self.base = f"https://api.cloudflare.com/client/v4/accounts/{account_id}/alerting/v3"
        self.issues = f"https://api.cloudflare.com/client/v4/accounts/{account_id}/workers/observability/issues"

    def __call__(self, method, path, body=None):
        # Paths under /automations belong to the Workers Issues API, the rest to alerting/v3.
        base = self.issues if path.startswith("/automations") else self.base
        req = urllib.request.Request(
            base + path,
            method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"Authorization": f"Bearer {self.token}", "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(req, timeout=30) as resp:
                return json.load(resp).get("result")
        except urllib.error.HTTPError as e:
            raise SystemExit(f"{method} {path}: HTTP {e.code}\n{e.read().decode()}")

    def our_policies(self):
        ours = [p for p in self("GET", "/policies") or [] if p["name"].startswith(PREFIX)]
        names = [p["name"] for p in ours]
        dupes = sorted({n for n in names if names.count(n) > 1})
        if dupes:
            # A name -> id map would silently keep one and leave the rest
            # firing forever, untouched by apply.
            raise SystemExit(f"duplicate owned policies on the account, delete the extras: {dupes}")
        return {p["name"]: p for p in ours}

    def our_automations(self):
        listed = (self("GET", "/automations") or {}).get("automations", [])
        return {a["name"]: a for a in listed if a["name"].startswith(PREFIX)}

    def webhook_id(self):
        return next((h["id"] for h in self("GET", "/destinations/webhooks") or [] if h["name"] == WEBHOOK_NAME), None)

    def upsert_webhook(self, url):
        hook_id = self.webhook_id()
        body = {"name": WEBHOOK_NAME, "url": url}
        if hook_id:
            # The URL is write-only, so it can't be compared; rewriting it is idempotent.
            self("PUT", f"/destinations/webhooks/{hook_id}", body)
            return hook_id
        return self("POST", "/destinations/webhooks", body)["id"]


def main(argv):
    cmd = argv[1] if len(argv) > 1 else ""
    if cmd not in ("apply", "plan", "export"):
        raise SystemExit(__doc__)
    definitions = load_definitions()
    cf = Cloudflare(os.environ["CLOUDFLARE_API_TOKEN"], os.environ["CLOUDFLARE_ACCOUNT_ID"])

    if cmd == "export":
        name = " ".join(argv[2:])
        policy = next((p for p in cf("GET", "/policies") or [] if p["name"] == name), None)
        if policy is None:
            raise SystemExit(f"no policy named {name!r}")
        entry = {k: policy[k] for k in POLICY_FIELDS if k in policy}
        entry["name"] = name if name.startswith(PREFIX) else PREFIX + name
        entry["severity"] = "notify"
        print(json.dumps(entry, indent=2))
        return

    # `plan` only reads, so it compares against the webhook as it stands; with
    # none yet, every policy differs and reads as create/update, as apply would.
    webhook_id = cf.upsert_webhook(os.environ["ALERTS_SLACK_WEBHOOK_URL"]) if cmd == "apply" else cf.webhook_id()
    emails = [e.strip() for e in os.environ.get("ALERTS_EMAIL", "").split(",") if e.strip()]
    bodies = {d["name"]: body_for(d, webhook_id, emails) for d in definitions}
    actions = plan(bodies, cf.our_policies())
    for action, name, _ in actions:
        print(f"{action:9} {name}")
    if cmd == "apply":
        for action, name, policy_id in actions:
            if action == "create":
                cf("POST", "/policies", bodies[name])
            elif action == "update":
                cf("PUT", f"/policies/{policy_id}", bodies[name])
            elif action == "delete":
                cf("DELETE", f"/policies/{policy_id}")

    # Automations need their policy's id, so they follow the policies. `plan`
    # may not have one yet (policy still to create) and uses a placeholder.
    policy_ids = {n: p["id"] for n, p in cf.our_policies().items()}
    auto_bodies = {
        d["name"]: automation_body(d, policy_ids.get(d["name"], "<new policy>"))
        for d in definitions
        if "issues_automation" in d
    }
    for action, name, auto_id in plan_automations(auto_bodies, cf.our_automations()):
        print(f"{action:9} automation {name}")
        if cmd != "apply":
            continue
        if action == "create":
            cf("POST", "/automations", auto_bodies[name])
        elif action == "update":
            cf("PUT", f"/automations/{auto_id}", auto_bodies[name])
        elif action == "delete":
            cf("DELETE", f"/automations/{auto_id}")


if __name__ == "__main__":
    main(sys.argv)
