#!/usr/bin/env python3
"""Check that mail-organizer's Nix options and Rust config fields stay in sync."""
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
config_rs = (root / "src/config.rs").read_text()
module_nix = (root / "nix/module.nix").read_text()

fields = {}
for struct in ("Config", "TelemetryConfig", "LlmConfig", "Account"):
    match = re.search(rf"pub struct {struct} \{{(.*?)\n\}}", config_rs, re.S)
    if not match:
        sys.exit(f"missing pub struct {struct} in src/config.rs")
    fields[struct] = set(re.findall(r"^\s*pub ([a-z_][a-z0-9_]*):", match.group(1), re.M))

mapping = {
    "Config": {
        "db": None, "listen": "listen", "metrics_listen": "metricsListen",
        "allowed_hosts": "allowedHosts", "write_cap": "writeCap",
        "trace_url_template": "traceUrlTemplate", "telemetry": "telemetry",
        "llm": "llm", "accounts": "accounts",
    },
    "TelemetryConfig": {
        "enabled": "enable", "endpoint": "endpoint",
        "service_name": "serviceName", "sample_ratio": "sampleRatio",
    },
    "LlmConfig": {
        "account_id": "accountId", "api_token_file": "apiTokenFile",
        "model": "model", "auto_file": "autoFile", "threshold": "threshold",
        "budget": "budget", "account_thresholds": None,
    },
    "Account": {
        "name": None, "preset": "preset", "login": "login",
        "password_file": "passwordFile", "card": "card", "threshold": "threshold",
    },
}
missing = []
for struct, expected in mapping.items():
    for field in sorted(fields[struct]):
        if field not in expected:
            missing.append(f"src/config.rs {struct}.{field} has no module option mapping")
    for field, option in expected.items():
        if option is None:
            continue
        if not re.search(rf"^\s*{re.escape(option)}\s*=\s*(?:mkOption|mkEnableOption|\{{)", module_nix, re.M):
            missing.append(f"nix/module.nix has no option {option} for {struct}.{field}")

module_options = set(re.findall(r"^\s*([A-Za-z][A-Za-z0-9]*)\s*=\s*(?:mkOption|mkEnableOption)", module_nix, re.M))
covered = {option for expected in mapping.values() for option in expected.values() if option is not None}
covered |= {"enable", "package", "ruleFile", "dashboardFile"}
unknown = sorted(module_options - covered)
for option in unknown:
    missing.append(f"nix/module.nix option {option} is not mapped to a config field")
if missing:
    print("\n".join(missing), file=sys.stderr)
    sys.exit(1)
