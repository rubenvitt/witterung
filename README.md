# Witterung

Persönliche Wetter-App: ein Aggregator auf dem Homelab kombiniert Apple WeatherKit,
Open-Meteo (mehrere Modelle), Bright Sky/DWD und Pirate Weather und beliefert eine
SwiftUI-App mit Widgets.

Stand: **M0–M7 umgesetzt**: Server (Quellen, Konsens, Jetzt/Nowcast/Warnungen, Push über ntfy,
Geräte-Anmeldung), iOS-App mit Widgets und Radarkarte ([ios/README.md](ios/README.md), per
TestFlight verteilt) und
Web-App unter `/` ([web/README.md](web/README.md)). WeatherKit und Pirate Weather warten auf ihre
Zugänge.
Dazu ein MCP-Server unter `/mcp`, damit Claude Vorhersagen, Warnungen und Orte abfragen kann
(siehe [MCP verbinden](#mcp-verbinden)).
API: [docs/api.md](docs/api.md), Format und Quellen: [docs/schema.md](docs/schema.md).
Plan und Meilensteine: [docs/plan.md](docs/plan.md), Stack-Entscheidung:
[ADR 0001](docs/adr/0001-backend-stack.md).

```
iPhone-App / Widget ─┐
Browser ─────────────┤
Claude (MCP) ────────┼─► Traefik ─► witterung (Rust, SQLite) ─► WeatherKit, Open-Meteo,
                     │   (TLS)       Pocket-ID-Login              Bright Sky/DWD, Pirate Weather
```

## Lokal entwickeln

```fish
cd server
set -x WITTERUNG_DEV_AUTH true   # Anmeldung ohne Pocket ID, nur über localhost
cargo run
# http://localhost:8080 – /health ist öffentlich, /api/v1/me braucht Anmeldung
```

Tests: `cargo test` (der OIDC-Ablauf läuft gegen einen lokalen Mock-Anbieter mit frisch
erzeugten RSA-Schlüsseln).

## Betrieb auf dem Homelab

1. **Pocket ID:** OIDC-Client anlegen, Callback `https://witterung.rubeen.dev/auth/callback`,
   vertraulicher Client (mit Secret).
2. **DNS:** `witterung.rubeen.dev` muss auf den Server zeigen.
3. **Stack:** `deploy/docker-compose.yml` nach `~/server/witterung/` kopieren, in `server.sh` (`SERVICES`) registrieren, daneben `.env` aus
   `deploy/.env.example` befüllen und `data/` anlegen (`sudo chown 10001:10001 data`).
   Das Image ist privat: einmal `docker login ghcr.io -u rubenvitt`.
4. `docker compose up -d`, dann `https://witterung.rubeen.dev` öffnen und anmelden.

Jeder Push auf `main` baut `ghcr.io/rubenvitt/witterung` für amd64 und arm64 und legt ein
GitHub-Deployment an. Ausgerollt wird es nur, wenn Witterung im `deploy-agent` eingetragen
ist (`~/server/deploy-agent/targets`); sonst von Hand: `~/server/server.sh update witterung`.

### Konfiguration

Per Env nur der Bootstrap; Orte und alles Weitere werden in der App eingestellt.

| Variable | Zweck |
|---|---|
| `WITTERUNG_PUBLIC_URL` | öffentliche Adresse (Cookies, OIDC-Callback) |
| `WITTERUNG_BIND` | Adresse im Container, Standard `0.0.0.0:8080` |
| `WITTERUNG_DATA_DIR` | SQLite-Verzeichnis, Standard `./data` |
| `WITTERUNG_OIDC_ISSUER`, `_CLIENT_ID`, `_CLIENT_SECRET` | Pocket ID |
| `WITTERUNG_OIDC_ALLOWED_EMAIL` oder `_ALLOWED_SUBJECT` | die eine Person, die sich anmelden darf |
| `WITTERUNG_SESSION_SECRET` | ≥ 32 Zeichen, HMAC-Schlüssel für Sitzungen |
| `WITTERUNG_DEV_AUTH` | nur lokal: Anmeldung ohne Pocket ID über localhost |
| `WITTERUNG_WEATHERKIT_KEY_FILE` (oder `_KEY`), `_KEY_ID`, `_TEAM_ID`, `_SERVICE_ID` | WeatherKit, alle vier oder keiner |
| `WITTERUNG_PIRATE_WEATHER_KEY` (oder `_KEY_FILE`) | Pirate Weather |
| `WITTERUNG_APNS_KEY_FILE` (oder `_KEY`), `_KEY_ID`, `_TEAM_ID`, `_TOPIC` | Live-Aktivitäten per APNs, die ersten drei zusammen oder keiner; `_TOPIC` = Bundle-ID, Standard `dev.rubeen.witterung` |
| `WITTERUNG_JEV_KEY` (oder `_KEY_FILE`), `_MODEL` | Jev (TypeSafe) ordnet die Hinweise von „Im Blick“, siehe [docs/api.md](docs/api.md#entscheidung-jev); Standardmodell `jev-latest` |

Open-Meteo und Bright Sky laufen ohne Zugang. Für WeatherKit den `.p8`-Schlüssel nach
`~/server/witterung/secrets/weatherkit.p8` legen (lesbar für uid 10001), in der Compose-Datei
`./secrets/weatherkit.p8:/run/secrets/weatherkit.p8:ro` einhängen und die vier Variablen
setzen. Ein kaputter Schlüssel lässt den Server gar nicht erst starten.

Für Live-Aktivitäten, die der Server auch bei geschlossener App startet und aktualisiert,
braucht er einen APNs-Schlüssel: im Apple-Developer-Konto unter Keys einen Schlüssel mit
„Apple Push Notifications service (APNs)“ anlegen (ein vorhandener WeatherKit-Schlüssel geht,
wenn APNs dort angehakt ist), als `secrets/apns.p8` ablegen und wie den WeatherKit-Schlüssel
einhängen, dann `WITTERUNG_APNS_KEY_FILE=/run/secrets/apns.p8`, `_KEY_ID` und `_TEAM_ID`
setzen. Die App-ID `dev.rubeen.witterung` braucht dafür die Capability Push Notifications.
Ohne Schlüssel startet die App die Aktivität selbst, nur solange sie offen ist.

Orte und Push lassen sich in der App bzw. Web-App einstellen; ohne Oberfläche geht es auf
dem Server per `docker exec`:

```fish
docker exec witterung witterung place-add Uelzen 52.9656 10.5594 notify
# Token für einen Client ohne Browser (z. B. die Mac-Menüleiste), steht nur einmal auf stdout:
docker exec witterung witterung device-add Mac-Leiste
# ntfy (läuft als eigener Dienst ~/server/ntfy, Zugangsdaten dort in credentials.txt):
grep '^token:' ~/server/ntfy/credentials.txt | cut -d' ' -f2 | tr -d '\n' \
  | docker exec -i witterung witterung notify-set http://ntfy:80 witterung
```

Push kommt über die ntfy-App (Server `https://ntfy.rubeen.dev`, Topic `witterung`, Konto
`iphone` aus `credentials.txt`): neue DWD-Warnung ab Stufe 2 und Regen in < 30 min laut Radar,
für Orte mit `notify`. Die Datenbank wird nachts nach `data/backups/` gesichert (7 Tage).

### Tracing und Logs (OpenTelemetry)

| Variable | Zweck |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` | OTLP-Empfänger (HTTP/protobuf), z. B. `http://otel-gateway:4318`; `/v1/traces` hängt der Server an. **Ohne die Variable wird nichts gesendet.** |
| `OTEL_SERVICE_NAME` | Dienstname in den Traces, Standard `witterung` |
| `WITTERUNG_LOG_FORMAT` | `json` oder `text`; ohne Angabe JSON genau dann, wenn Traces gesendet werden |
| `RUST_LOG` | filtert nur die Logzeilen (Standard `info`), nicht die Spans |

Gesendet werden Spans (Sampler ParentBased(AlwaysOn), gebündelt, beim Beenden geleert): je
Anfrage einer mit Route-Vorlage (`GET /api/v1/places/{id}/forecast`, Elternkontext aus
`traceparent`, 5xx = Fehler; `/health` ohne `traceparent` bekommt keinen), je Abruf einer
Quelle ein Client-Span mit `witterung.source` (`open_meteo`, `bright_sky`, `weatherkit`,
`pirate_weather`, `dwd_observation`, `dwd_alerts`, `dwd_radar`, `dwd_geoserver`, außerdem
`ntfy`, `apns`, `jev`, `oidc`) samt Status und Fehlerart, je Datenbankzugriff ein `sqlite`-Span
mit Datei und Zeile des Aufrufers. Jede Poll-Runde (minütlich) und jeder Radar-Vorabruf ist ein
eigener Trace; darin je fälliger Quelle ein Span `fetch <quelle>`. Keine URLs (Pirate Weather
trägt den Schlüssel im Pfad), keine Query-Strings, Koordinaten, Bodys oder Tokens; als
Span-Ereignis nur Warnungen und Fehler. Ausgehende Anfragen bekommen `traceparent`. Im
JSON-Log steht in jeder Zeile innerhalb eines Spans `"trace_id"` und `"span_id"`, darüber
verlinkt Grafana von Loki nach Tempo.

## MCP verbinden

Endpunkt: `https://witterung.rubeen.dev/mcp` (Streamable HTTP). Werkzeuge: `list_places`,
`get_forecast`, `get_alerts`, `get_source_status`, `create_place`, `update_place`, `delete_place`
(Details in [docs/api.md](docs/api.md#mcp-agenten)).

**claude.ai** (und die Claude-Apps): Einstellungen → Connectoren → Eigenen Connector hinzufügen,
URL `https://witterung.rubeen.dev/mcp`, sonst nichts eintragen. claude.ai registriert sich selbst
(OAuth), schickt dich über die Pocket-ID-Anmeldung auf eine Freigabeseite, und nach „Erlauben“
steht der Connector bereit. Trennen geht in der Web-App unter Verwaltung → Verbundene Apps.

**Claude Code:** Mit einem Geräte-Token (Web-App unter Verwaltung → Geräte oder
`docker exec witterung witterung device-add Claude-Code`):

```sh
claude mcp add --transport http --scope user witterung https://witterung.rubeen.dev/mcp \
  --header "Authorization: Bearer wt_…"
```

Ohne Anmeldung erreichbar sind dafür nur die OAuth-Metadaten unter `/.well-known/*` und die
Endpunkte unter `/oauth/*` (Registrierung begrenzt; Token gibt es nur über eine Freigabe mit
Sitzung). Wer vor Traefik eine IP-Allowlist oder Forward-Auth schaltet, muss `/mcp`,
`/.well-known/*` und `/oauth/*` ausnehmen, sonst erreicht claude.ai den Connector nicht.
