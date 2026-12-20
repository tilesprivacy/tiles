# HACKING.md

This guide will help you set up a reproducible development environment for Tiles. Tiles supports two environments: `prod` (production) and `dev` (development). These instructions assume you are setting up for local development.

## Prerequisites

- [Rust & Cargo](https://www.rust-lang.org/tools/install)
- [`just`](https://github.com/casey/just) (for task management)
- [Python 3.13](https://www.python.org/downloads/)
- [`uv`](https://docs.astral.sh/uv/) (for fast Python dependency management)
- [Git](https://git-scm.com/)

## Setup Steps

1. **Clone the repository:**

   ```sh
   git clone https://github.com/tilesprivacy/tiles.git
   cd tiles
   ```

2. **Install Rust dependencies:**

   If you're new to Rust, see [Rust Install Guide](https://www.rust-lang.org/tools/install).

   ```sh
   cargo build
   ```

3. **Install project task runner:**

   [`just`](https://github.com/casey/just) provides easy command shortcuts.

   ```sh
   cargo install just      # or use your OS package manager
   ```

4. **Set up the Python server environment:**

   - Make sure [`uv`](https://docs.astral.sh/uv/) is installed:

     ```sh
     pip install uv
     ```

   - Sync Python dependencies:

     ```sh
     cd server
     uv sync
     cd ..
     ```

5. **Provision the inference engine:**

   Tiles runs inference through a `llama-server` binary. Fetch it for your platform:

   ```sh
   ./scripts/fetch_llama_server.sh
   ```

   - macOS: downloads the official prebuilt Metal release into `server/bin/`.
   - Linux: downloads the official prebuilt CPU release into `server/bin/`. `tiles run` and the Tiles app offer to download the GPU engine (CUDA or Vulkan) the first time a model runs.

   Then symlink the dev assets into `.tiles_dev/tiles/`:

   ```sh
   ./scripts/setup_dev_layout.sh
   ```

   The default model (`unsloth/gemma-4-12b-it-GGUF`, Q4_K_M) is downloaded automatically on the first `cargo run`. A different quantization can be selected in the modelfile with `FROM unsloth/gemma-4-12b-it-GGUF:Q8_0` (ollama-style tag). MTP speculative decoding auto-enables when the model ships an MTP head (`mtp-*.gguf` next to the main model); disable with `[llama] mtp = false` in config.toml.

### Embedding Pi

[Pi](https://github.com/badlogic/pi-mono) is a minimal coding agent for agentic harness. We embed Pi in Tiles so that it can sit in between the CLI and inference layer to provide more powerful features for the regular knowledge work, agent harness and whatever that comes in future is just an extension away thus making Tiles flexible and can ride the wave of standards.

Current approach on how we integrate Pi is, we pack the pi bun binary with the tiles installer and use Pi in rpc mode from Tiles. So Pi interacts with the Tiles model inference and communicates with the Tiles Pi via stdin, stdout json.


#### Setting up PI

For development,  Tiles expect a `pi` folder under `.tiles_dev/tiles/` (This folder is created first time when we run tiles from the root directory with `cargo run`). We can run `just build_w_pi` which will handle downloading and extracting the relevant Pi binary.



## Running Tiles (Development)

On first run, Tiles saves the development database key alongside the databases
with owner-only permissions. The default location is
`.tiles_dev/tiles/data/.dev_db_passkey`, inside the Git-ignored `.tiles_dev/`
directory. Keep the key file with your databases so later runs can open them.

To override the saved key, set `TILES_DEV_DB_PASSWORD` to a 64-character
hexadecimal key before starting Tiles. If you already have a development database
from an older build, set this variable to the original key in every shell that
starts Tiles. A mismatched key can cause SQLCipher to report
`file is not a database`. If you no longer have the original key, delete the
Git-ignored `.tiles_dev/` directory to start with a fresh development database.

Open two terminal windows:

1. **Terminal 1: Start the server**

   From the project root:

   ```sh
   just serve
   ```

2. **Terminal 2: Run the Rust CLI**

   From the root directory:

   ```sh
   cargo run

   ```

> **Tip:** Refer to the `justfile` for additional common commands and automation. For troubleshooting, see [CONTRIBUTING.md](CONTRIBUTING.md) and open an issue if you need help.

### Rolling the common database back to version 6

**A binary downgrade leaves the database alone.** The old migrator will
promptly tell you the database is too damn new. Stop every Tiles process
and back up the current data directory, including the database key and any
WAL files. Open `common_v2.db` with SQLCipher and the existing key. Leave
`chats_v2.db` alone.

Run `PRAGMA user_version;` first. **Proceed only for version 7 or 8.**
The transaction recreates the empty version 6 licenses table and preserves
unrelated writes. It discards cached grants and their generations.
Run each statement in order. On any error, issue `ROLLBACK;` and stop.

```sql
BEGIN IMMEDIATE;
DROP TABLE IF EXISTS license_generations;
DROP TABLE licenses;
CREATE TABLE licenses (
    key TEXT PRIMARY KEY,
    polar_status TEXT NOT NULL,
    active INTEGER NOT NULL,
    activation_id TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
PRAGMA user_version = 6;
COMMIT;
```

Verify that `PRAGMA user_version;` returns `6` and `PRAGMA integrity_check;`
returns `ok` before starting the older binary. After upgrading again, refresh
the grant with the same device identity or activate again.

## Building Tiles installer (Development)

Install [venvstacks](https://github.com/lmstudio-ai/venvstacks?tab=readme-ov-file#installing) for portable py runtime

From the project root do,

```sh
just bundle # Creates the compressed zip in dist/
```

Set the `ENV` in install.sh to `dev`

```sh
just install
```

Now `tiles` should be available in PATH


## Additional Resources

- [Tiles Book](https://tiles.run/book)
- [Download Page](https://tiles.run/download)
- [Community & Support](https://go.tiles.run/discord)
