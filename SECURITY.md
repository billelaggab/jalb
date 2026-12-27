# Security Policy

## Supported versions

The project is in planning and has no releases yet. After the first release,
security fixes will target the latest version only.

| Version | Supported |
|---|---|
| Latest release | Yes |
| Older releases | No |

## Reporting a vulnerability

**Do not open a public issue.** Report privately through GitHub
(**Security → Report a vulnerability**) or by email at `<security-email>`.

Please include:
- Affected version and operating system
- Steps to reproduce, or a proof of concept
- The expected impact

Remove real cookies, tokens and personal links from your report.

## What to expect
- Acknowledgment within 7 days
- An initial assessment within 14 days
- A fix or mitigation plan based on severity

We ask that you allow time for a fix before public disclosure. Reporters are
credited unless they prefer to stay anonymous.

## In scope
- Command or argument injection through URLs or site metadata
- Writing files outside the chosen download folder
- Exposure of cookies, tokens or other sensitive data
- Insecure download or update of external tools

## Out of scope
- Vulnerabilities in `yt-dlp`, `ffmpeg`, `gallery-dl` or `deno` themselves;
  report them to those projects. Problems in how Jalb uses them are in scope.
- DRM bypass requests