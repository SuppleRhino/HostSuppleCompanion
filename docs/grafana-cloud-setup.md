# Grafana Cloud setup guide (Host v0.3.0 observability)

Status: shipped as `observability/README.md` with Host v0.3.0. UI paths and limits follow Grafana Cloud documentation as of Dec 2026.

This guide takes you from an empty Grafana Cloud stack to working dashboards:

```text
Host (metrics + logs) --OTLP/HTTPS--> Grafana Cloud OTLP gateway
                                          +--> Mimir (Prometheus) --> dashboards, alerts
                                          +--> Loki               --> snapshot history, host events

Optional: Grafana Cloud --Infinity + PDC--> Host /api/v1/history/months/YYYY-MM (raw JSON tables)
```

The OTLP path is the primary one: Grafana Cloud stores the data, so long time charts, Explore and alerts are fast and keep working when the host is offline. The Infinity path is a bonus reader for the raw monthly JSON files; it is not needed for the dashboards. Part D covers setting up the Grafana MCP server so an AI agent can apply the dashboards and alert rule and verify them for you; the manual import in Part C always works without it.

---

## Part A - Grafana Cloud setup (one time)

### A1. Find your OTLP endpoint and instance ID

1. Sign in at `grafana.com` and open your stack (Grafana Cloud Portal).
2. Open the **OpenTelemetry** tile: **Configure** (from the stack overview) or in Grafana go to **Connections > Add new connection > OpenTelemetry**.
3. Note these two values from the tile:
   - **Endpoint** (`OTEL_EXPORTER_OTLP_ENDPOINT`), for example `https://otlp-gateway-prod-us-east-0.grafana.net/otlp`. Copy it exactly: it includes `/otlp` and is region-specific.
   - **Instance ID** - the numeric username shown in the Basic auth header of the connection snippet (for example `123456`).

Do not add `/v1/metrics` or `/v1/logs` to the endpoint in the host config; the OpenTelemetry SDK appends those paths itself.

### A2. Create a least-privilege write token

The token only needs to write metrics and logs. Do not reuse a read token or an admin token.

1. In Grafana (inside your stack), go to **Administration > Cloud access policies** (some versions show it as **Administration > Users and access > Cloud access policies**).
2. Click **Create access policy**.
3. **Display Name:** `Supple Companion Host`.
4. **Scopes:** add `metrics:write` and `logs:write`. If they are not listed, use the **Add scope** drop-down.
5. Leave **Label selectors** and **IP ranges** empty (unless you want to restrict the host's source IP).
6. Click **Create**.
7. Open the new policy and click **Add token**.
8. **Display name:** `supple-companion-host`. Set an expiration date if you want one - when it expires, exports stop.
9. Click **Create** and copy the token now; it is shown only once.

The **Generate token** button on the OpenTelemetry tile also creates a suitable access policy/token. Either token works; the manual policy above keeps the scopes limited to write-only.

Organization-wide alternative: Cloud Portal > your organization > **Security > Access Policies > Create access policy**, choose the stack in **Realm**, then add the same two scopes and a token.

### A3. Check the auto-provisioned data sources

In Grafana go to **Connections > Data sources**. Grafana Cloud normally creates two data sources for the stack:

- `grafanacloud-<stack-slug>-prom` (Prometheus/Mimir) - for the metrics
- `grafanacloud-<stack-slug>-logs` (Loki) - for the logs

No changes are needed on them; the dashboards ask you to pick these two data sources at import time. If a data source is missing, add it (Prometheus or Loki) with the stack's instance URL, Basic auth username = instance ID, password = a token with `metrics:read` / `logs:read`.

### A4. Retention

How long Mimir and Loki keep data depends on the stack's plan (check the stack's usage/retention settings in the Cloud Portal). The host's `history\` files are the permanent archive and are kept regardless of cloud retention.

---

## Part B - Configure the host

### B0. The easy path: the installer's Grafana Cloud page (Host v0.3.0+)

When you run `HostSuppleCompanion-Setup-0.3.0.exe` on the host, the wizard has an optional **Grafana Cloud** page after the install folder:

1. Tick **Send metrics and logs to Grafana Cloud (OTLP)**.
2. Paste the **OTLP endpoint**, **Instance ID** and **Access policy token** from A1/A2.
3. Click **Test connection** (or just Next). Setup sends a tiny probe log + metric through the same exporter the service uses and reports the result:
   - `metrics: OK (200)`, `logs: OK (200)` -> settings are saved and the service starts exporting.
   - 401 / 403 / 404 / timeout -> a dialog explains what to fix and offers **Retry**, **Continue anyway** (saves the settings; exports start when connectivity is fixed) or **Skip Grafana** (installs without OTLP).
4. The finish page shows `Grafana Cloud: connected` or `Grafana Cloud: not configured`.

On upgrades the page keeps existing OTLP settings unless you tick **Change**. If you skip the page, failed the test and chose Skip, or are configuring an existing install, use B1-B3 below.

### B1. Edit `config.json` (manual path)

Edit `C:\ProgramData\SuppleCompanionHost\config.json` as administrator. Keep the existing `bind`, `port`, `dataFile` and `token` values and add the `history` and `otlp` sections:

```json
{
  "bind": "0.0.0.0",
  "port": 47832,
  "dataFile": "C:\\ProgramData\\SuppleCompanionHost\\companion-data.json",
  "token": "<existing LAN token>",
  "history": {
    "enabled": true,
    "dir": "C:\\ProgramData\\SuppleCompanionHost\\history",
    "changeIntervalMinutes": 60,
    "heartbeatHours": 12,
    "historyToken": "<generated read-only token, printed by show>"
  },
  "otlp": {
    "enabled": true,
    "endpoint": "https://otlp-gateway-prod-REGION.grafana.net/otlp",
    "instanceId": "123456",
    "token": "<token from A2>",
    "metricsEnabled": true,
    "logsEnabled": true,
    "metricsIntervalSeconds": 60
  }
}
```

Notes:

- `instanceId` is the numeric ID from A1, as a string. `token` is the token from A2. The host builds the header `Authorization: Basic base64(instanceId:token)` itself.
- Existing config files without these sections keep working (history on, OTLP off).
- Never commit this file; it contains the LAN token and the Grafana token.
- Both signals are on by default. For metrics only, set `"logsEnabled": false` (stops snapshot/host-event logs and drops the small Loki ingest); the Prometheus dashboards and alert are unaffected. Traces and profiles are never sent.

### B2. Restart the service and check the config

```powershell
sc.exe stop SuppleCompanionHost
sc.exe start SuppleCompanionHost
& "C:\Program Files\Supple Companion Host\supple-companion-host.exe" show
```

`show` prints the app connection details, the history folder, the history URL and read-only token, and `OTLP: enabled -> otlp-gateway-prod-...` (never the OTLP token). If the config is invalid, the service logs the error to `host.log` and keeps running without OTLP.

### B3. Test the OTLP connection

```powershell
& "C:\Program Files\Supple Companion Host\supple-companion-host.exe" otlp-test
```

Expected output:

```text
metrics: OK (200)
logs: OK (200)
```

The command exits `0` on success and `1` with the HTTP status/error on failure (see Part D).

Then force a snapshot so there is something to see:

```powershell
& "C:\Program Files\Supple Companion Host\supple-companion-host.exe" snapshot
```

The service also captures snapshots on its own (startup, hourly on change, 12-hour heartbeat).

### B4. Network requirements

- Outbound **HTTPS 443** from the host to `otlp-gateway-prod-<region>.grafana.net` (the exact host from A1).
- No inbound firewall changes and no new Windows services.
- If the host needs an HTTP proxy, set `HTTPS_PROXY` (and `NO_PROXY` if needed) for the service environment; the exporter honours the standard proxy environment variables.

---

## Part C - Verify in Grafana

Data takes up to one export interval (60 s by default) plus 1-2 minutes of ingest delay to appear. The first metric sample is sent right after service start.

### C1. Metrics (Explore)

1. Open **Explore**, select the stack's Prometheus data source.
2. Run `supple_character_level` with the time range set to **Last 15 minutes**.
3. Check the labels: `character`, `character_id`, `class`, `faction`, `race`, `status`, plus `job="supple/supple-companion-host"` and `instance="<hostname>"`.

Metric names are OTel names with dots replaced by underscores (Grafana Cloud rule). The table lists the expected Prometheus names; if a name differs, use the metric auto-complete in Explore - the `otlp-test` and implementation verification will confirm the final names.

| Prometheus metric | Labels | Meaning | Example PromQL |
| --- | --- | --- | --- |
| `supple_character_info` | character_id, character, class, faction, race, status, role | one series per tracked character (created and planned), value `1` | `max by (character, class, faction, status) (supple_character_info)` |
| `supple_character_level` | character_id, character, class, faction, race, status | level of each created character | `max by (character) (supple_character_level)` |
| `supple_character_profession_skill` | above + profession | skill 0-300 per known profession | `max by (character, profession) (supple_character_profession_skill)` |
| `supple_character_talent_points_available` | character attrs | max talent points for the level | `supple_character_talent_points_available` |
| `supple_character_talent_points_spent` | character attrs | points actually spent | `supple_character_talent_points_spent` |
| `supple_character_talent_points_planned` | character attrs | `talentPlan` entries | `supple_character_talent_points_planned` |
| `supple_character_checklist_done` / `_total` | character attrs | checklist progress | `100 * supple_character_checklist_done / supple_character_checklist_total` |
| `supple_character_crafting_done` / `_total` | character attrs | crafting items progress | `100 * supple_character_crafting_done / supple_character_crafting_total` |
| `supple_character_currency_copper` | character attrs | total copper | `supple_character_currency_copper / 10000` (gold) |
| `supple_roster_characters` | status | roster count by status | `sum by (status) (supple_roster_characters)` |
| `supple_roster_characters_by_faction` | faction | roster count by faction | `sum by (faction) (supple_roster_characters_by_faction)` |
| `supple_roster_max_level` | - | highest created level | `supple_roster_max_level` |
| `supple_history_snapshots_total` | - | stored snapshots | `supple_history_snapshots_total` |
| `supple_history_last_snapshot_timestamp_seconds` | - | unix time of latest snapshot | `time() - max(supple_history_last_snapshot_timestamp_seconds)` (staleness, seconds) |
| `supple_store_revision` | - | current store revision | `supple_store_revision` |

Notes:

- Character-level metrics other than `supple_character_info` only exist for created characters; planned to created changes, renames or deletions start/end series. Use `max by (character)` in panels.
- The `otlp-test` / installer test log and metric arrive as `supple.companion.otlp_test` (label `source="cli"`) and are not used by the dashboards.
- No unit is set on the character gauges on purpose: in OTel a gauge with unit `1` gets a `ratio` suffix in Prometheus. The timestamp gauge uses unit `s`, which is what produces the `_seconds` suffix.

### C2. Logs (Explore)

1. Open **Explore**, select the stack's Loki data source.
2. Use the label browser or run these LogQL queries (time range Last 15 minutes):

```logql
# everything from the host
{service_name="supple-companion-host"}

# snapshot records only (log attribute stored as structured metadata)
{service_name="supple-companion-host"} | event="snapshot"

# host events only (start, stop, saved revision, errors, ...)
{service_name="supple-companion-host"} | event != "snapshot"

# snapshot JSON body parsed into fields
{service_name="supple-companion-host"} | event="snapshot" | json
```

How OTLP maps into Loki on Grafana Cloud:

- Resource attributes `service.name`, `service.namespace`, `service.instance.id` become index labels `service_name`, `service_namespace`, `service_instance_id`. Use `{service_name="supple-companion-host"}` (add `service_namespace="supple"` if you want to be explicit).
- Log attributes (`event`, `reason`, `changed`, `revision`, `characters`, `schema`) and severity become structured metadata; filter them with `| event="snapshot"`. Dots become underscores.
- The snapshot body is the log line: compact JSON of the full snapshot. `| json` parses top-level fields (`revision`, `reason`, `roster`, `characters`, ...).

### C3. Import the dashboards

Three dashboard JSON files ship in `observability/dashboards/`, designed as a navigational set (start on Roster, drill into a character or the host; every dashboard links to the other two):

- `supple-companion-roster.json` (UID `supple-companion-roster`) - **home**. Roster created/planned counts, highest level, average checklist completion, snapshot freshness, roster growth, level bar gauge, faction split, a characters table (level sparkline, class, faction, status, checklist %, gold; click a name to open the character journey) and recent snapshots from Loki.
- `supple-companion-character.json` (UID `supple-companion-character`) - **drill-down**. Character picker variable, hero stats (level, talent points, checklist %, gold), level progression, profession skills, talent points, checklist/crafting completion and gold over time.
- `supple-companion-host.json` (UID `supple-companion-host`) - **ops**. Snapshot age with green/amber/red thresholds (link from the Roster freshness tile), snapshots stored, store revision, snapshot age and revision over time, snapshots-per-day cadence and snapshot records + host events from Loki.

If you run metrics only (`logsEnabled: false`), hide or remove the Loki panels on the Roster and Host dashboards; every Prometheus panel and the alert still work.

To import each one:

1. Grafana menu: **Dashboards > New > Import**.
2. **Upload dashboard JSON file** and select the file (or paste its contents).
3. Grafana prompts for the data sources referenced by the dashboard (`DS_PROMETHEUS`, `DS_LOKI`): choose the stack's Prometheus and Loki data sources from A3.
4. Click **Import** (optionally pick or create a folder such as `Supple Companion`), then **Save**.

If your Grafana version does not prompt for data sources, open the imported dashboard > **Settings > Variables**, edit `DS_PROMETHEUS` and `DS_LOKI` and select the data sources, then save.

Dashboard tips: time picker presets include 7d/30d/90d/1y; level and skill panels use step-style lines with "Connect null values: Step after" so flat periods between snapshots draw as a level line.

### C4. Optional: alert when snapshots go stale

Alerting works because metrics live in Grafana Cloud even when the host is offline.

1. **Alerting > Alert rules > New alert rule**.
2. Name: `Supple Companion host snapshots stale`.
3. Query: data source = stack Prometheus, expression `time() - max(supple_history_last_snapshot_timestamp_seconds)`. The value is seconds since the newest snapshot (or a long time since the last sample if the host stopped exporting).
4. Reduce: **Last**. Condition: **Is above** `50400` (14 hours; heartbeat is 12 h plus 2 h grace).
5. **Define alert condition** / evaluation: evaluate every `15m`, pending for `15m`.
6. **Alert state if no data**: set to **Alerting**. Without this a stopped host (no fresh samples) would silently become No Data instead of firing.
7. Choose a contact point (email, Slack, or the default) and save in a folder such as `Supple Companion`.

### C5. Optional: Infinity datasource for raw history (LAN or via PDC)

Use this when you want tables or ad-hoc checks over the raw monthly JSON (`history\months\YYYY-MM.json`). Charts and alerts should stay on the OTLP metrics above.

**If Grafana can reach the host directly** (Grafana on the LAN, VPN, or a tunnel): skip to step 2.

**Grafana Cloud needs Private data source connect (PDC)** to reach a LAN host. The PDC agent runs on the LAN and opens an outbound SSH tunnel to Grafana Cloud; no inbound port is opened.

1. In Grafana go to **Connections > Private data source connections**, create/select a network, open **Configuration Details**, generate a token (`pdc-signing:write`) and note `GCLOUD_HOSTED_GRAFANA_ID` and `GCLOUD_PDC_CLUSTER`.
   - Download the `pdc-agent` binary for Windows from `github.com/grafana/pdc-agent/releases`, or run it with Docker.
   - Binary hosts need OpenSSH 9.2 or newer installed (see the PDC docs).
   - Run it as a service with: `pdc -token <TOKEN> -cluster <CLUSTER> -gcloud-hosted-grafana-id <ID> -ssh-flag="-o PermitRemoteOpen=<host-lan-ip>:47832"` so the tunnel can only reach the host API port.
   - Allow outbound SSH 22 to `private-datasource-connect.<CLUSTER>.grafana.net` and HTTPS 443 to `private-datasource-connect-api.<CLUSTER>.grafana.net`.
   - Wait for the connected-agents count to show 1, then continue.
2. **Connections > Data sources > Add new data source > Infinity**.
3. **Connection:** Base URL `http://<host-lan-ip>:47832`; **Allowed hosts** add the same host/IP (required when auth is configured).
4. **Authentication:** Bearer token -> paste the host's read-only `historyToken` from `show` (never the main LAN token).
5. **Network settings:** if using PDC, select the **Private data source connection** created in step 1.
6. **Save & test**.

Example Infinity query (Explore or a Table panel):

- Type: JSON, Method: GET, URL: `/api/v1/history/months/2026-12` (relative to the Base URL), Parser: Backend / JQ.
- Root/columns: `$` for the raw array (`capturedAt`, `reason`, `revision`, `roster`, ...), or flatten characters with JQ:

```jq
. as $s | $s.characters[] | {capturedAt: $s.capturedAt, character: .name, level: .level, faction: .faction, class: .class}
```

- For time-series panels, set the time column to `capturedAt` (RFC 3339) and the numeric column to `level`.
- Other routes: `/api/v1/history/index`, `/api/v1/history/latest`.
- Without PDC: any Grafana that can reach `http://<host-lan-ip>:47832` works with the same data source configuration minus the PDC setting.
- Infinity is not built for large datasets; the monthly arrays are small (KB to low MB), so this is fine for history tables.

---

## Part D - Optional: build and verify dashboards with the Grafana MCP server

The Grafana MCP server lets an AI agent (for example OpenCode) create the folder, push dashboards, run PromQL/LogQL checks, inspect panel renders and create the staleness alert rule directly against your stack. It is a build-time tool only - the host keeps sending data via OTLP, and MCP is not involved at runtime.

### D1. Choose a server

| | Grafana Cloud MCP server (hosted) | OSS `mcp-grafana` (local) |
| --- | --- | --- |
| Endpoint | `https://mcp.grafana.com/mcp/<stack>.grafana.net` | local process (Docker or binary), `stdio` or HTTP |
| Auth | OAuth 2.1 in the browser, user-scoped | Service account token, scoped to the service account role |
| Requirements | Grafana Assistant available on the stack, terms accepted, role that can write dashboards/alerts | Any Grafana 9+; a service account with Editor (or a custom role) |
| Notes | Counts as an Assistant active user on the stack; OAuth token refreshes for 30 days, then re-authorize | Write tools are on by default; do not pass `--disable-write` |

Use the hosted server when Assistant is available. Use the local OSS server if Assistant is not on the stack, or if you want the agent's permissions pinned to a dedicated service account.

### D2. Connect OpenCode to the Grafana Cloud MCP server

1. Run (once, outside OpenCode's config files):

```sh
opencode mcp add grafana --global --url https://mcp.grafana.com/mcp/<stack>.grafana.net
opencode mcp list
```

2. In OpenCode run `/mcps`, pick `grafana`, and complete the browser sign-in.
3. On the consent page:
   - **Access level:** keep **Read access** and tick **Write access**. Leave **Query any data source** off (not needed for Prometheus/Loki/dashboards).
   - **Tool areas:** tick **Dashboards**, **Observability**, **Alerting & incident response**. Add **Administration** only if you want the agent to install the Infinity plugin; leave **Raw API & CLI** and **Grafana Assistant** off.
4. `opencode mcp list` should now show `grafana` as connected.

The agent then has the relevant tools, including `list_datasources`, `create_folder`, `update_dashboard`, `get_dashboard_by_uid`, `run_panel_query`, `get_panel_image`, `query_prometheus`, `list_prometheus_metric_names`, `query_loki_logs`, `list_loki_label_names`, `alerting_manage_routing` and `alerting_rules_write`.

### D3. Local OSS alternative (service account)

1. In Grafana create a service account: **Administration > Users and access > Service accounts > Add service account** (name `mcp-grafana`, role **Editor** or a custom role with dashboards/folders write, alert rules write and datasource read) -> **Add token** -> copy the token.
2. Set `GRAFANA_SERVICE_ACCOUNT_TOKEN` as a user environment variable on this machine (do not commit it), then launch OpenCode so it inherits the variable.
3. Add the server to OpenCode config (`opencode.jsonc`):

```jsonc
{
  "mcp": {
    "servers": {
      "grafana": {
        "type": "local",
        "command": ["docker", "run", "-i", "--rm", "-e", "GRAFANA_URL", "-e", "GRAFANA_SERVICE_ACCOUNT_TOKEN", "grafana/mcp-grafana", "-t", "stdio"],
        "environment": {
          "GRAFANA_URL": "https://<stack>.grafana.net",
          "GRAFANA_SERVICE_ACCOUNT_TOKEN": "{env:GRAFANA_SERVICE_ACCOUNT_TOKEN}"
        }
      }
    }
  }
}
```

You can also run the binary built from `github.com/grafana/mcp-grafana/releases` instead of Docker. The OSS server's `run_panel_query` category is off by default; `query_prometheus` and `query_loki_logs` are enough for verification, or the category can be enabled with `--enabled-tools`.

### D4. What the agent does automatically

Once the host is exporting data (Part B and C done), ask the agent to bootstrap/refresh the dashboards. The expected flow:

1. `list_datasources` -> find the stack's Prometheus and Loki data sources and note their UIDs.
2. Find or create the folder `Supple Companion` (UID `supple-companion`).
3. Apply the three dashboards `observability/dashboards/supple-companion-roster.json`, `supple-companion-character.json` and `supple-companion-host.json`: replace the `DS_PROMETHEUS` / `DS_LOKI` placeholders with the real data source objects, keep the stable UIDs (`supple-companion-roster`, `supple-companion-character`, `supple-companion-host`), save message = commit SHA. Verify dashboard links and the Character table data link (`var-character`) work in the created dashboards.
4. Confirm the real metric names with `list_prometheus_metric_names` (regex `^supple_`) and `query_prometheus`; if a name differs from the table in C1, fix the repo JSON and re-push.
5. Confirm logs with `query_loki_logs` for `{service_name="supple-companion-host"}` and `{service_name="supple-companion-host"} | event="snapshot"`.
6. Run `run_panel_query` on every panel of all three dashboards over a real time range, and `get_panel_image` for a visual check. Fix any panel errors before reporting done.
7. Read existing contact points with `alerting_manage_routing`, then create the staleness alert rule from C4 with `alerting_rules_write` in folder `supple-companion` (no-data state = Alerting). The agent must not create contact points or change notification policies without asking.
8. Report the dashboard URLs and what is still manual (list below).

| Task | Automated via MCP | Still manual |
| --- | --- | --- |
| Data source lookup / mapping | Yes | - |
| Folder + dashboards create/update | Yes | - |
| Metric and log verification | Yes | - |
| Panel validation + render check | Yes | - |
| Alert rule (existing contact point) | Yes | Contact point creation / notification policy changes |
| Infinity plugin + datasource | Plugin install and non-secret settings | Bearer token, PDC selection (and PDC agent install) |
| OTLP write token, endpoint, instance ID | No | Cloud Portal (A1/A2) |
| Host `config.json`, service restart, `otlp-test` | No | On the host (Part B) |

### D5. Guardrails

- Repo JSON is the source of truth. Change the repo first, push via MCP, and never edit dashboards outside the `Supple Companion` folder. Stable UIDs make each push an update rather than a duplicate.
- Keep `DS_PROMETHEUS` / `DS_LOKI` placeholders in the repo files so manual import (C3) keeps working; resolve them only in the copy sent to Grafana.
- Never put secrets (OTLP token, host tokens, PDC token) into MCP prompts or dashboard JSON.
- Revoke access when done: hosted MCP via the Assistant connection settings; local MCP by deleting the service account token.
- Hosted MCP tool areas are in public preview. If the consent page shows no tool areas, a Write connection gets every area including Raw API & CLI; in that case use the local OSS server with a dedicated service account instead.

---

## Part E - Troubleshooting

| Symptom | Likely cause | Fix |
| --- | --- | --- |
| `otlp-test` prints `metrics: 401` / `logs: 401` | Wrong instance ID or token, token expired/deleted, stray whitespace | Re-copy both from the stack; check the token in Cloud access policies; recreate if expired |
| `otlp-test` prints `403` | Token lacks the write scope | Add `metrics:write` and `logs:write` to the policy (or use a new token) |
| `otlp-test` prints `404` | Endpoint missing `/otlp`, wrong region of the gateway, or a signal path was added | Paste the `OTEL_EXPORTER_OTLP_ENDPOINT` value verbatim; the host appends `/v1/metrics` and `/v1/logs` |
| Installer **Test connection** fails with the same errors | Same causes as `otlp-test`; the installer calls the same probe (`otlp-check`) | Fix the value and Retry, or choose Skip Grafana and configure later with B1-B3 |
| `otlp-test` times out / TLS error | Outbound 443 blocked, proxy needed | `Test-NetConnection <gateway-host> -Port 443`; set `HTTPS_PROXY` for the service |
| `otlp-test` OK but nothing in Explore | Export interval + ingest delay, wrong time range, old binary still running | Wait 2-3 min and use Last 15 minutes; restart the service after upgrading; check metric names with auto-complete |
| No metrics after a while, logs still arrive | `metricsEnabled` false or metric name mismatch | Check `config.json`, check `otlp-test`, query `{job="supple/supple-companion-host"}` in Prometheus label browser |
| No logs in Loki | Wrong label or missing structured metadata filter | Query `{service_name="supple-companion-host"}` first, then add `| event="snapshot"` |
| No history files / snapshots | History disabled or folder not writable | Check `host.log`; run `supple-companion-host.exe snapshot`; verify permissions under ProgramData |
| Dashboard panels show "Datasource not found" | Import did not map the variables | Edit dashboard variables `DS_PROMETHEUS` / `DS_LOKI` and pick the stack data sources |
| Infinity health check fails via PDC | PDC agent not connected, OpenSSH too old, token lacks `pdc-signing:write`, host firewall blocks 47832 from the agent machine | Check connected-agents count, agent logs (`-log.level=debug`), and the host firewall rule |
| Freshness alert never fires when host is off | Grafana alert "no data" handling left at default | Set the alert rule's no-data state to **Alerting** |
| MCP tools missing `update_dashboard` / `alerting_rules_write` | Consent chose Read only or missing tool areas | Reconnect via `/mcps` with Write access and the Dashboards/Observability/Alerting areas |
| MCP connected but Prometheus/Loki tools fail | No Observability area, or datasource permissions | Reconnect with Observability; check the data sources work in Explore |

---

## Data and secrets summary

- Sent to Grafana Cloud via OTLP: compact snapshot summaries (character name, realm, faction, race, class, role, status, level, profession ids and skill ranks, talent point counts, checklist/crafting counts, currency) and host operational log lines.
- Never sent: character notes, checklist text, talent names, crafting lists, the LAN bearer token, the host history token, or the OTLP token.
- Stored on the host: `config.json` (LAN token, history read token, OTLP instance ID and token), `history\` files. Restrict `C:\ProgramData\SuppleCompanionHost` to Administrators and SYSTEM.
- The history read token can only call `GET /api/v1/history/*`; it cannot read or write the store.
- Rotate the OTLP token by deleting it in Cloud access policies, adding a new token, updating `config.json`, and restarting the service.
