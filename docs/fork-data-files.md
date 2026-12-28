# Fork data-file convention (`kv.json` + descriptive db name)

**Status: fork convention (English-first fork). Upstream does not follow this — upstream keeps a single SQLite database named `agent2api.db` holding everything (config, gateway keys, accounts, runtime).**

This document is the reference for why the fork splits storage across **two descriptive file names**, how the **original `agent2api.db` name is handled**, and the rules contributors must follow to keep the convention intact.

---

## 1. The two descriptive names and what each one is in charge of

| File (in the app's config directory) | In charge of | Why this name |
|---|---|---|
| `kv.json` | **The config layer**: gateway keys (incl. `expiresAt` / `rpmLimit`), routing/workspace config, provider settings, migration markers, everything upstream stored in the db's `kv` table | Human-readable JSON: reviewable diffs, hand-editable in an emergency, trivially backed up / synced, no sqlite tooling needed |
| `agent2api.db -- NOT the upstream db -- .json is in charge -- holds much less (accounts + runtime only).db` | **The runtime layer**: accounts table (credentials, priorities), logs, request stats, debug traffic, checkin records, assistant sessions/images | The filename itself is the warning label — anyone who sees it knows what it is, what outranks it, and that it is *not* the upstream database |

### Why split at all

Upstream's single-db design puts config rows next to high-churn runtime tables (logs/stats). The fork separates them by *change pattern*:

- **Config** changes rarely and matters most; it deserves the auditability and portability of a plain JSON file ("`.json` is in charge" — at read time, non-reserved config wins from `kv.json` over any db rows).
- **Runtime data** is append-heavy and transactional (WAL); it stays in sqlite where that model wins.

The result: the db "holds much less" than upstream's — only what genuinely belongs in a database.

### Reserved keys stay in the db

A fixed allowlist of internal-state keys (panel admin/tokens/sessions, desktop settings, task state, model caches, proxy pool, cloud-sync state, migration markers, …) intentionally remains db-backed — see `RESERVED_KV_KEYS` in `server/db/schema.rs`. Those keys are not user-facing config; they are program state. **`kv.json` is the authority for everything else.**

---

## 2. How the original `agent2api.db` name is handled

The name `agent2api.db` now means exactly one thing in the fork: **"a database created by upstream code."** The fork never creates one and never reads one directly. Two mechanisms cover it:

### 2a. One-time adoption (code, automatic)

On startup, if the descriptive db file does not exist and a **regular file** named `agent2api.db` is present in the config directory, the fork renames it (together with its `-wal` / `-shm` siblings) to the descriptive name and adopts it. This makes an upgrade from any upstream or pre-fork build zero-loss and one-time. Guarded in `server/db/mod.rs` (adoption requires `legacy.is_file()` — see 2b for why).

### 2b. Physical no-birth clamp (operator-level, recommended)

Because upstream binaries still write `agent2api.db`, an operator can make that name *physically impossible to create*:

```bat
cd /d "C:\Users\Administrator\.agent2api"
rmdir /s /q "agent2api.db" 2>nul & del "agent2api.db" 2>nul
mkdir "agent2api.db"
attrib +r "agent2api.db"
```

A **read-only directory** now sits on the name. Any attempt to create a *file* named `agent2api.db` — by an upstream binary, a stray tool, or accident — fails immediately with `EISDIR` / "Permission denied". The directory is inert: the fork never reads, writes, or renames it (the `is_file()` guard in 2a is what makes that safe).

**Install the clamp before running anything upstream again on a machine that has been forked.** It is the belt-and-suspenders pair with the code-side rename guard: code handles the legitimate old file; the clamp makes the illegitimate new one impossible.

---

## 3. Best-practice rules for contributors

1. **Config data never goes into the db.** New persisted settings belong in `kv.json` (via the kv-store file backend). If you add config to the db, file-wins-over-db will silently shadow it — write it to the file side instead.
2. **Never create, open, or read a file named `agent2api.db`.** It exists in the code only as `LEGACY_FILE_NAME` for the one-time adoption rename. Do not log to it, back it up by name, or reference it in UI copy as if it were current.
3. **New db-side stores are runtime-only.** Logs, stats, sessions, caches — the transactional/append-heavy things. Anything a user would call "a setting" is `kv.json`.
4. **New top-level files get descriptive names.** A filename should say what it holds and, where confusion with upstream is possible, that the `.json` is in charge. Two good examples are the two files above; follow their pattern (descriptive + self-identifying, not generic).
5. **Keep `RESERVED_KV_KEYS` authoritative.** When adding program state, add the key there (db-backed) only if it is internal state, not user config.
6. **On deployments, install the 2b clamp before first launch**, and only then start the fork (or an adoption migration, if arriving from upstream — the clamp must not exist yet for the rename to see the legacy file, so: adopt first, clamp second).

### Deployment order recap (upgrade from an upstream install)

```text
1. Stop the running (upstream) app.
2. Start the fork once — it renames agent2api.db -> descriptive name (zero-loss adoption).
3. Verify kv.json was seeded from the old db's config rows (configMigrated marker).
4. Install the read-only directory clamp on the now-free agent2api.db name.
```

---

## 4. The port contest: 3065 is A2A's, ignore every other port Karing lists

The gateway serves the **inherited upstream port: `3065`** (panel and API on
the same port — `http://127.0.0.1:3065/` and `/v1`). This is the one port to
remember; it is not expected to change.

If you also run the Karing proxy manager, its settings screen lists a slew of
ports (`mixed_port` 3067, `mixed_direct_port`, `mixed_forword_port`,
`control_port` 3057, `cluster_port` 3050, `html_board_port` 3072).
**Ignore all of them except one**: the only port that ever competes with A2A
is Karing's `mixed_direct_port`. When that is set to 3065, Karing holds the
port and A2A cannot start.

How to resolve the contest (either works):

1. **Recommended — one-time setting in Karing:** change Karing's
   `mixed_direct_port` to any free port (e.g. 3075). It is a secondary
   "direct mode" listener; Karing's actual proxy port (`mixed_port` 3067 —
   which A2A's proxy pool references) is a different port and stays
   untouched. After that, A2A and Karing coexist permanently with zero
   arbitration.
2. **Take turns:** leave Karing as-is and simply don't run both at once.
   Whoever arrives second loses 3065.

Symptom worth knowing: if 3065 is already held when A2A starts, A2A fails
fast and any client still polling (e.g. a media player pointed at the
gateway) sees the "local gateway is exiting, cannot process requests" error. That message means **the port was lost — not that
your data is broken.** Free the port and start A2A again; the seeded data
comes up unchanged.

Note for anyone reading A2A's restored proxy pool: its `karing` entry points
at `127.0.0.1:3067` — that is Karing's real proxy port, **not** the contest
port. Do not confuse the two.

## 5. Quick facts

- Config directory: `%USERPROFILE%\.agent2api` (desktop install), or `AGENT2API_PROXY_HOME` when set.
- `kv.json` wins over db rows for non-reserved config; db remains the store for accounts + runtime + the reserved allowlist.
- Seeing a plain `agent2api.db` in a fork config directory is a red flag: it either means a pre-adoption legacy file (the fork will rename it on next start) or an upstream binary ran here (the clamp prevents this — install it, §2b).
