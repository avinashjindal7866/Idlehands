# Releasing Idlehands

1. Set the version in `Cargo.toml` (`[workspace.package] version`), `apps/desktop/package.json` and
   `apps/desktop/src-tauri/tauri.conf.json`.
2. Tag and push: `git tag v0.2.0 && git push origin v0.2.0`.
3. `.github/workflows/release.yml` builds, into a **draft** GitHub release:
   - macOS universal `.dmg` (Apple silicon + Intel)
   - Linux `.deb` and AppImage
   - Windows `.exe` (NSIS) and `.msi`
   - command-line archives (`idlehands`, `idlehands-server`) with `.sha256` files
   - `latest.json` for auto-update (when the update key is set)
4. Check the draft, then publish it. Installed apps pick it up within 6 hours (Settings → Check for updates for now).

## Signing (turns on by itself when these GitHub secrets exist)

Add them under GitHub → Settings → Secrets and variables → Actions.

| Secret | What it is |
| --- | --- |
| `TAURI_SIGNING_PRIVATE_KEY` | The update key: contents of `~/.tauri/idlehands-updater.key` (made on the maintainer's Mac). Its public half is in `tauri.conf.json`. Without it, releases build but apps cannot auto-update to them. Keep a backup: a lost key means shipping a new public key by hand. |
| `TAURI_SIGNING_PRIVATE_KEY_PASSWORD` | Empty for the current key |
| `APPLE_CERTIFICATE` | Developer ID Application certificate exported as `.p12`, base64 (`base64 -i cert.p12`) |
| `APPLE_CERTIFICATE_PASSWORD` | The `.p12` password |
| `APPLE_SIGNING_IDENTITY` | e.g. `Developer ID Application: Your Name (TEAMID)` |
| `APPLE_ID`, `APPLE_PASSWORD`, `APPLE_TEAM_ID` | For notarization; `APPLE_PASSWORD` is an app-specific password |
| `WINDOWS_CERTIFICATE` | Code-signing certificate as `.pfx`, base64 |
| `WINDOWS_CERTIFICATE_PASSWORD` | The `.pfx` password |

Without the Apple secrets the `.dmg` is unsigned: macOS asks people to right-click → Open the first time. Without the
Windows ones, SmartScreen warns until the download builds reputation.

```bash
gh secret set TAURI_SIGNING_PRIVATE_KEY < ~/.tauri/idlehands-updater.key
gh secret set TAURI_SIGNING_PRIVATE_KEY_PASSWORD --body ""
```
