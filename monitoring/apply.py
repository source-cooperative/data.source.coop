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

A policy may carry an "issues_automation" ({"service"}).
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
ALERTING = "/alerting/v3"
AUTOMATIONS = "/workers/observability/issues/automations"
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
    return {
        "name": definition["name"],
        "policyId": policy_id,
        "service": definition["issues_automation"]["service"],
        "afterOccurrences": 1,
        "enabled": True,
    }


class Cloudflare:
    def __init__(self, token, account_id):
        self.token = token
        self.base = f"https://api.cloudflare.com/client/v4/accounts/{account_id}"

    def __call__(self, method, path, body=None):
        req = urllib.request.Request(
            self.base + path,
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
        ours = [p for p in self("GET", ALERTING + "/policies") or [] if p["name"].startswith(PREFIX)]
        names = [p["name"] for p in ours]
        dupes = sorted({n for n in names if names.count(n) > 1})
        if dupes:
            # A name -> id map would silently keep one and leave the rest
            # firing forever, untouched by apply.
            raise SystemExit(f"duplicate owned policies on the account, delete the extras: {dupes}")
        return {p["name"]: p for p in ours}

    def our_automations(self):
        listed = [a for a in (self("GET", AUTOMATIONS) or {}).get("automations", []) if a["name"].startswith(PREFIX)]
        names = [a["name"] for a in listed]
        dupes = sorted({n for n in names if names.count(n) > 1})
        if dupes:
            # As for policies: a name -> automation map would hide the extras, which keep notifying.
            raise SystemExit(f"duplicate owned automations on the account, delete the extras: {dupes}")
        # Renamed to the request-body fields so `plan` can compare them.
        return {
            a["name"]: {"id": a["id"], "name": a["name"], "policyId": a["ansPolicyId"], "service": a["service"],
                        "afterOccurrences": a["threshold"], "enabled": a["enabled"]}
            for a in listed
        }

    def webhook_id(self):
        return next((h["id"] for h in self("GET", ALERTING + "/destinations/webhooks") or [] if h["name"] == WEBHOOK_NAME), None)

    def upsert_webhook(self, url):
        hook_id = self.webhook_id()
        body = {"name": WEBHOOK_NAME, "url": url}
        if hook_id:
            # The URL is write-only, so it can't be compared; rewriting it is idempotent.
            self("PUT", f"{ALERTING}/destinations/webhooks/{hook_id}", body)
            return hook_id
        return self("POST", ALERTING + "/destinations/webhooks", body)["id"]


def main(argv):
    cmd = argv[1] if len(argv) > 1 else ""
    if cmd not in ("apply", "plan", "export"):
        raise SystemExit(__doc__)
    definitions = load_definitions()
    cf = Cloudflare(os.environ["CLOUDFLARE_API_TOKEN"], os.environ["CLOUDFLARE_ACCOUNT_ID"])

    if cmd == "export":
        name = " ".join(argv[2:])
        policy = next((p for p in cf("GET", ALERTING + "/policies") or [] if p["name"] == name), None)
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

    def run(label, path, wanted, actions):
        for action, name, obj_id in actions:
            print(f"{action:9} {label}{name}")
            if cmd == "apply" and action != "unchanged":
                method = {"create": "POST", "update": "PUT", "delete": "DELETE"}[action]
                cf(method, path if action == "create" else f"{path}/{obj_id}", wanted.get(name))

    # An automation points at its policy, so drop the stale ones before the
    # policies they reference are deleted.
    automations = cf.our_automations()
    wanted_autos = {d["name"] for d in definitions if "issues_automation" in d}
    stale = [("delete", n, a["id"]) for n, a in sorted(automations.items()) if n not in wanted_autos]
    run("automation ", AUTOMATIONS, {}, stale)
    run("", ALERTING + "/policies", bodies, plan(bodies, cf.our_policies()))
    # Creates and updates need their policy's id, so they follow the policies. `plan`
    # has none for a policy it would create (None, which reads as a create anyway).
    policy_ids = {n: p["id"] for n, p in cf.our_policies().items()}
    auto_bodies = {
        d["name"]: automation_body(d, policy_ids.get(d["name"])) for d in definitions if "issues_automation" in d
    }
    run("automation ", AUTOMATIONS, auto_bodies, [a for a in plan(auto_bodies, automations) if a[0] != "delete"])


if __name__ == "__main__":
    main(sys.argv)
