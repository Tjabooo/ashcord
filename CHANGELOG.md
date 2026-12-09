# Changelog

All notable changes to this project are listed here ([Keep a Changelog](https://keepachangelog.com), [SemVer](https://semver.org)).

## [Unreleased]

- New local CAs also exclude every IP address. The DNS name constraint alone left addresses open, so a
  leaked CA key could still sign for a site reached by address (`https://192.168.1.1`). A CA made by
  v0.1.0 keeps its old constraint: to renew it run `ashcord untrust`, delete `ca.pem` and `ca.key`
  (`ashcord paths` shows where), then `ashcord setup`.
- Unindent: a code block with a blank line made of no-break or other wide spaces no longer crashes the
  request (and, with it, every plugin until Ashcord was restarted).
- `logs/messages.jsonl` is created readable by its owner only (Linux, macOS).

## [0.1.0] - 2026-11-10

- First release.
