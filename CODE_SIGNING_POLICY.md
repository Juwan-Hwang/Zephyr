# Code Signing Policy

## Signing provider

Free code signing provided by [SignPath.io](https://about.signpath.io/), certificate by [SignPath Foundation](https://signpath.org/).

## Roles

Zephyr is maintained by [Juwan Hwang](https://github.com/Juwan-Hwang), who acts as author, reviewer, and approver. Every release signing request is approved manually before the certificate is applied. Contributions arrive as pull requests and are reviewed before merge.

## What gets signed

Only the official Windows release artifacts are signed:

- NSIS installer (`Zephyr_*_windows-x86_64-setup-full.exe`, `Zephyr_*_windows-aarch64-setup-full.exe`, `Zephyr_*_windows-x86_64-setup-lite.exe`, `Zephyr_*_windows-aarch64-setup-lite.exe`)
- MSI package (`Zephyr_*_windows-x86_64*-full.msi`, `Zephyr_*_windows-aarch64*-full.msi`, `Zephyr_*_windows-x86_64*-lite.msi`, `Zephyr_*_windows-aarch64*-lite.msi`)
- The application and service executables inside those packages (`Zephyr.exe`, `zephyr-service.exe`), signed before they are bundled, and the same signed `Zephyr.exe` inside the portable packages (`Zephyr_x64-portable.zip`, `Zephyr_arm64-portable.zip`)

The bundled Mihomo core (`zephyr-mihomo.exe`) is an unmodified upstream build from [MetaCubeX](https://github.com/MetaCubeX/mihomo) and is not signed with this certificate. When both the app and the TUN service are this version or later, the service refuses to start the core unless its SHA-256 matches the one the app computed before starting it. A TUN service installed by an older version does not check the digest: it can start a replaced core, and the app then detects the mismatch from the digest the service reports and tries to stop that core; that it has exited is not always confirmed. An older app sends no digest, so the service has nothing to compare.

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
Get-AuthenticodeSignature -FilePath .\Zephyr.exe, .\service\zephyr-service.exe
```

Once the TUN service is installed, it runs from its own copy, so check that one too:

```powershell
Get-AuthenticodeSignature -FilePath "$env:ProgramData\Zephyr\service\zephyr-service.exe"
```

A missing file is reported as an error rather than skipped.

A TUN service installed by an earlier Zephyr release keeps its own copy through upgrades, and releases before this one did not sign `zephyr-service.exe`. If that copy has no signature, remove the TUN service in Settings and install it again from the new release; the reinstalled copy is the signed one from the installation folder.

The status must be **Valid** and the signer **SignPath Foundation**. You can also right-click the file → Properties → Digital Signatures.

## Source

Zephyr is open source under the MIT license. The build and signing workflow lives in `.github/workflows/release.yml`.
