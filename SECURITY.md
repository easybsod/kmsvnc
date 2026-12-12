# Security

kmsvnc exposes the active display and can inject local input. Treat access
to it as equivalent to privileged remote desktop access.

- Bind to loopback and use an authenticated, encrypted tunnel or gateway.
- Never expose unauthenticated RFB to an untrusted network. VNC security
  type 2 uses legacy DES, is limited to eight password bytes and does not
  encrypt frames or input. A password alone is not an Internet-facing
  security boundary.
- Avoid publishing service arguments, credentials, screenshots, logs or
  host-specific configurations. A password provided on the command line
  may be visible to other local processes or service diagnostics.
- Run only on trusted hosts; root, CAP_SYS_ADMIN and uinput grant powerful
  access. Use `--no-input` for capture-only deployments when appropriate.

For a suspected vulnerability, use the repository's private vulnerability
reporting feature if enabled. Otherwise contact the maintainer privately
before posting details. Do not include credentials or sensitive captures
in public issues. No formal support SLA is promised.
