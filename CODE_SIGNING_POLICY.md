# Code Signing Policy

## Signing provider

Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

## Roles

Zephyr is maintained by [Juwan Hwang](https://github.com/Juwan-Hwang), who acts as author, reviewer, and approver. Every release signing request is approved manually before the certificate is applied. Contributions arrive as pull requests and are reviewed before merge.

## What gets signed

Only the official Windows release artifacts are signed:

- NSIS installer (`Zephyr_*_windows-x86_64-setup-full.exe`, `Zephyr_*_windows-aarch64-setup-full.exe`, `Zephyr_*_windows-x86_64-setup-lite.exe`, `Zephyr_*_windows-aarch64-setup-lite.exe`)
- MSI package (`Zephyr_*_windows-x86_64*-full.msi`, `Zephyr_*_windows-aarch64*-full.msi`, `Zephyr_*_windows-x86_64*-lite.msi`, `Zephyr_*_windows-aarch64*-lite.msi`)
- The application and service executables inside those packages (`Zephyr.exe`, `zephyr-service.exe`), signed before they are bundled, and the portable application (`Zephyr_*_x86_64-portable.exe`, `Zephyr_*_aarch64-portable.exe`), which is the same signed `Zephyr.exe`

The bundled Mihomo core (`zephyr-mihomo.exe`) is an unmodified upstream build from [MetaCubeX](https://github.com/MetaCubeX/mihomo) and is not signed with this certificate. When the TUN service runs it, the service refuses the file unless its SHA-256 matches the one the app computed before starting it.

Artifacts are built by GitHub Actions directly from the source in this repository and submitted to SignPath from that workflow only.

## Privacy

This program connects to the services listed in the [privacy policy](PRIVACY.md) for the purposes described there, and to user-configured destinations such as subscription hosts, proxy servers, and custom test addresses. It also carries proxied application traffic to destinations chosen by those applications. User-configured destinations are not limited to the hosts named in the privacy policy. It has no accounts, collects no usage statistics, and has no server of its own.

## Verifying a download

On Windows, check the signature with PowerShell:

```powershell
Get-ChildItem .\Zephyr_*.exe, .\Zephyr_*.msi -File -ErrorAction SilentlyContinue | Get-AuthenticodeSignature
```

To check the installed binaries, run this in the folder Zephyr was installed to:

```powershell
Get-ChildItem .\Zephyr.exe, .\zephyr-service.exe -File -ErrorAction SilentlyContinue | Get-AuthenticodeSignature
```

The status must be **Valid** and the signer **SignPath Foundation**. You can also right-click the file → Properties → Digital Signatures.

## Source

Zephyr is open source under the MIT license. The build and signing workflow lives in `.github/workflows/release.yml`.
