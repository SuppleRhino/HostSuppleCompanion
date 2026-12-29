# Supple Companion Host

This service stores the shared Supple Companion app data on a Windows machine on a local network. It is used by the Remote Supple Companion app on Windows and Android.

The service listens for HTTP requests on a local network port, checks a bearer token, and reads or writes one JSON data file. It runs as a Windows service and starts automatically with Windows.

It also keeps a local history of compact snapshots and can send metrics and logs to Grafana Cloud through OpenTelemetry (OTLP). Both are optional; local history is on by default.

## Install

Run `HostSuppleCompanion-Setup-0.3.0.exe` on the Windows host machine. Setup needs administrator rights.

Setup does these jobs:

- Installs the host service in `C:\Program Files\Supple Companion Host`.
- Creates the configuration and data files in `C:\ProgramData\SuppleCompanionHost`.
- Generates random access tokens and writes the connection details to `connection.txt` in the same folder.
- Asks for optional Grafana Cloud settings (OTLP endpoint, instance ID, access policy token) and tests the connection before continuing. This page can be skipped; the rest of the host works without it.
- Registers the `SuppleCompanionHost` Windows service and starts it.
- Adds a Windows firewall rule for TCP port `47832` on private and domain networks.
- Restricts `config.json` and `connection.txt` to Administrators, SYSTEM and the installing user.

The finish page has an option to open `connection.txt`. It contains the URL and tokens to enter in the companion app and for history access, plus the Grafana Cloud result.

Uninstalling removes the service, the program files and the firewall rule. The files in `C:\ProgramData\SuppleCompanionHost` stay in place so data is not lost.

## Check the host

Setup installs `Host_Checker.ps1` in `C:\Program Files\Supple Companion Host`. Run it from an administrator PowerShell on the host to check the config, service, listener, firewall rule, LAN address, HTTP API, history snapshot age and OTLP settings.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "C:\Program Files\Supple Companion Host\Host_Checker.ps1"
```

Add `-TestOtlp` to send a test log record and metric to Grafana Cloud and report the result:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "C:\Program Files\Supple Companion Host\Host_Checker.ps1" -TestOtlp
```

From a client PC, pass the host URL and token:

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\Host_Checker.ps1 -HostUrl "http://192.168.1.50:47832" -Token "YOUR_TOKEN"
```

The script prints `[OK]`, `[WARN]` and `[FAIL]` lines, shows recent host log lines and service events, and ends with a numbered list of recommended fixes. The exit code is `0` when no failures are found and `1` when a failure is found.

## Files

`C:\ProgramData\SuppleCompanionHost\config.json` holds the bind address, port, data file path, LAN token, history settings and optional Grafana Cloud (OTLP) settings.

```json
{
  "bind": "0.0.0.0",
  "port": 47832,
  "dataFile": "C:\\ProgramData\\SuppleCompanionHost\\companion-data.json",
  "token": "generated-token",
  "history": {
    "enabled": true,
    "dir": "C:\\ProgramData\\SuppleCompanionHost\\history",
    "changeIntervalMinutes": 60,
    "heartbeatHours": 12,
    "historyToken": "generated-read-only-token"
  },
  "otlp": {
    "enabled": true,
    "endpoint": "https://otlp-gateway-prod-REGION.grafana.net/otlp",
    "instanceId": "123456",
    "token": "grafana-cloud-access-policy-token",
    "metricsEnabled": true,
    "logsEnabled": true,
    "metricsIntervalSeconds": 60,
    "environment": "home"
  }
}
```

Older config files without the `history` and `otlp` sections keep working: history defaults to on under `<host folder>\history`, and OTLP defaults to off. `historyToken` is a read-only token accepted only on the history routes. `logsEnabled` can be set to `false` for metrics-only export; traces and profiles are never sent.

`companion-data.json` holds the shared app data. It is written through a temporary file and then renamed so a partial write cannot replace a good file. Before each replacement, the current file is copied to `backups\companion-data-YYYYMMDDTHHMMSSZ-rNNNNNNNNNN.json` in the same folder. The host keeps the 10 most recent backups. To restore one, stop the service, copy the backup over `companion-data.json`, then start the service.

`history\` holds the local snapshot history:

- `months\YYYY-MM.json` - a JSON array of compact snapshots for that UTC month.
- `latest.json` - the most recent snapshot.
- `index.json` - summary of months and snapshot counts.

A snapshot is captured on startup when data changed (or the 12-hour heartbeat is overdue), at most hourly when the store changed, and at least every 12 hours even when nothing changed. Each snapshot has the schema version, capture time, reason (`startup`, `change`, `heartbeat`, `manual`), store revision, roster totals and one compact summary per character (status, level, faction, race, class, profession skills, talent point counts, checklist/crafting counts and currency). Free-text fields such as notes, checklist text and talent names are never included.

`connection.txt` lists the URL, tokens and file paths for the app setup screen and history access.

`host.log` records service start, stop, save, snapshot and error events. When the file reaches 1 MiB, the host rotates it to `host.log.1` and keeps up to two older files (`host.log.1` and `host.log.2`).

`C:\Program Files\Supple Companion Host\Host_Checker.ps1` runs the connection checks described above.

## Grafana Cloud and OpenTelemetry

See [observability/README.md](observability/README.md) for the full Grafana Cloud setup guide: create an access policy token (`metrics:write`, `logs:write`), configure the host (installer page or `config.json`), verify metrics and logs, import the Overview dashboard in `observability/dashboards/supple-companion-overview.json`, set up the staleness alert, optional Grafana MCP dashboard provisioning, and optional Infinity access to the raw history files.

The host sends OTLP/HTTP protobuf directly to the Grafana Cloud OTLP gateway. Metrics include per-character level, profession skill, talent points, checklist/crafting counts, currency, `supple.character.info` (one series per character including planned ones), roster counts, snapshot count, last snapshot timestamp and store revision. Logs include one structured record per snapshot plus mirrored host events. OTLP failures are written to `host.log` only and never affect store requests.

## Command line use

The installed program is a Windows service, but it also has console commands for setup and checks.

```powershell
$exe = "C:\Program Files\Supple Companion Host\supple-companion-host.exe"
& $exe show
& $exe init --data-dir "D:\CompanionData" --port 47832
& $exe console
& $exe snapshot
& $exe otlp-test
```

`show` prints the connection details, history folder/URL/read-only token and whether OTLP is enabled. `init` creates or updates the configuration and connection files; without OTLP options it keeps existing history and OTLP settings. `console` runs the HTTP service in the current window until Ctrl+C is pressed. `snapshot` captures a history snapshot now. `otlp-test` sends a test log record and metric using the saved config.

To configure Grafana Cloud from the command line:

```powershell
& $exe init --otlp-endpoint "https://otlp-gateway-prod-REGION.grafana.net/otlp" `
  --otlp-instance-id "123456" --otlp-token-file "C:\path\to\token.txt"
& $exe init --otlp-disable
```

`otlp-check` tests a connection without changing anything (used by the installer). The token comes from `--token-file`, the `SUPPLE_OTLP_TOKEN` environment variable or stdin:

```powershell
& $exe otlp-check --endpoint "https://otlp-gateway-prod-REGION.grafana.net/otlp" --instance-id "123456" --token-file "C:\path\to\token.txt"
```

It prints `metrics: OK (200)` / `logs: OK (200)` or a classified error (401, 403, 404, timeout/TLS) and exits `0` or `1`.

After changing settings, restart the service:

```powershell
sc.exe stop SuppleCompanionHost
sc.exe start SuppleCompanionHost
```

If the port changes, update or add the Windows firewall rule for the new port.

The host folder can also be moved for testing with the `SUPPLE_HOST_DIR` environment variable.

## HTTP API

All store routes need an `Authorization: Bearer <token>` header. The token comes from `config.json` or `connection.txt`. History routes accept the main token or the read-only `historyToken`.

### `GET /health`

Returns service status without the token.

```json
{ "ok": true, "service": "Supple Companion Host", "version": "0.3.0" }
```

### `GET /api/v1/ping`

Returns the same status with the token. The app uses this to test a connection.

### `GET /api/v1/store`

Returns the current store wrapper. A missing data file returns revision `0` and a null document.

```json
{
  "revision": 4,
  "updatedAt": "2026-12-24T13:30:00Z",
  "document": {
    "schema": 1,
    "characters": [],
    "tombstones": []
  }
}
```

### `PUT /api/v1/store`

Body:

```json
{
  "baseRevision": 4,
  "document": {
    "schema": 1,
    "characters": [],
    "tombstones": []
  }
}
```

If `baseRevision` matches the stored revision, the host writes the document, increases the revision and returns the new wrapper. If it does not match, the host returns HTTP `409` with the current wrapper in a `current` field. The app then merges and retries.

### `POST /api/v1/import`

Imports an existing `companion-data.json` from an app-data folder. The body holds the expected revision and the file contents. The file may be a host wrapper with a `document` field or a direct document with a `characters` list.

```json
{
  "baseRevision": 0,
  "data": {
    "revision": 3,
    "updatedAt": "2026-12-24T03:00:00.000Z",
    "document": {
      "schema": 1,
      "characters": [],
      "tombstones": []
    }
  }
}
```

The host validates the document, checks `baseRevision`, writes the new revision and returns the wrapper. Revision conflicts return HTTP `409` with the current wrapper in a `current` field. Bad data returns HTTP `400`.

Requests larger than 32 MiB are rejected.

### History routes

Need the main token or the read-only `historyToken` (the history token is rejected on store and import routes).

- `GET /api/v1/history/index` - `index.json` contents.
- `GET /api/v1/history/latest` - most recent snapshot, `404` if none exists yet.
- `GET /api/v1/history/months/{YYYY-MM}` - JSON array of snapshots for that month, `404` if the month has no file.

These routes are in the shape Grafana's Infinity data source reads directly (JSON array, bearer auth). Example Infinity query URL: `http://<host-ip>:47832/api/v1/history/months/2026-12`.

## Network notes

The host binds to `0.0.0.0` by default, so other devices on the same local network can reach it at `http://<host-ip>:47832`. Only allow the port on trusted networks. The token is the only access check, so do not forward the port from the internet. Use a VPN or tunnel if access away from home is needed later.
