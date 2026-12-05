# addon-manager

A terminal app for managing World of Warcraft addons. It is set up for the Forever client.

It can search GitHub, WoWInterface and CurseForge, install and update addons, and keep a lock file so you can rebuild your AddOns folder on another machine.

## Install

```sh
nix run .          # or: nix build
cargo run --release
```

The app needs `curl` and `unzip` on your `PATH`.

## Use

```sh
addon-manager [WOW_DIR]           # browse and manage addons
addon-manager install [WOW_DIR]   # install everything in the lock file that is missing or changed
addon-manager update [WOW_DIR]    # update every addon to its newest version
```

`WOW_DIR` defaults to `/Applications/World of Warcraft/_forever_`.

Main keys:

| Key | Action |
|---|---|
| `s` | search GitHub, WoWInterface and CurseForge |
| `i` / Enter | install the selected search result |
| `u` / `U` | update this addon / all addons |
| `d` | delete (moves it to the Trash) |
| `o` | open the addon's web page |
| `S` | restore missing or changed addons from the lock file |
| `?` | show all keys |

## Lock file

The lock file is `~/.config/addon-manager/addons.lock`. For each addon it stores the source, the exact version and a SHA-256 hash of every file. Put it under version control, and `addon-manager install` rebuilds the same addons anywhere.

Only addons installed from a registry can be rebuilt. Addons installed from a zip file, or tracked with `t`, have no download link.

## API keys (optional)

- **GitHub:** set `GITHUB_TOKEN` to raise the limit of 60 requests an hour.
- **CurseForge:** save your API key in `~/.secrets/curseforge-api-key`, or set `CURSEFORGE_API_KEY`. Without a key, CurseForge is skipped.
