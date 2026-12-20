#!/usr/bin/env python3
"""Validate Cat-Cord plugin manifests and the website catalog.

Each plugin lives in plugins/<id>/plugin.json. docs/plugins.json is the
generated catalog the website reads; it must match the manifests exactly
(same ids, statuses and names).
"""
import json
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PLUGINS_DIR = os.path.join(ROOT, "plugins")
CATALOG = os.path.join(ROOT, "docs", "plugins.json")
STATUSES = {"available", "partial", "planned", "not-applicable"}
REQUIRED = {"id", "name", "description", "status"}

errors = []
manifests = {}
for entry in sorted(os.listdir(PLUGINS_DIR)):
    path = os.path.join(PLUGINS_DIR, entry, "plugin.json")
    if not os.path.isfile(path):
        continue
    try:
        data = json.load(open(path, encoding="utf-8"))
    except json.JSONDecodeError as exc:
        errors.append(f"{path}: invalid JSON: {exc}")
        continue
    missing = REQUIRED - data.keys()
    if missing:
        errors.append(f"{path}: missing keys {sorted(missing)}")
    if data.get("id") != entry:
        errors.append(f"{path}: id '{data.get('id')}' does not match folder '{entry}'")
    if data.get("status") not in STATUSES:
        errors.append(f"{path}: status '{data.get('status')}' is not one of {sorted(STATUSES)}")
    if entry in manifests:
        errors.append(f"{path}: duplicate plugin id '{entry}'")
    manifests[entry] = data

try:
    catalog = json.load(open(CATALOG, encoding="utf-8"))
except (OSError, json.JSONDecodeError) as exc:
    errors.append(f"{CATALOG}: {exc}")
    catalog = []

catalog_by_id = {}
for item in catalog:
    pid = item.get("id")
    if pid in catalog_by_id:
        errors.append(f"{CATALOG}: duplicate id '{pid}'")
    catalog_by_id[pid] = item

for pid, data in manifests.items():
    item = catalog_by_id.get(pid)
    if item is None:
        errors.append(f"{CATALOG}: missing '{pid}'")
        continue
    for key in ("name", "status"):
        if item.get(key) != data.get(key):
            errors.append(f"{CATALOG}: '{pid}' {key} is '{item.get(key)}', manifest says '{data.get(key)}'")
for pid in catalog_by_id:
    if pid not in manifests:
        errors.append(f"{CATALOG}: '{pid}' has no plugins/{pid}/plugin.json")

counts = {}
for data in manifests.values():
    counts[data.get("status")] = counts.get(data.get("status"), 0) + 1

if errors:
    for err in errors:
        print(f"error: {err}", file=sys.stderr)
    sys.exit(1)
print(f"ok: {len(manifests)} plugins " + ", ".join(f"{k}={v}" for k, v in sorted(counts.items())))
