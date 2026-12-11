---
name: config-system
description: >
  Architecture and working rules for Saluki's configuration system and inventory. Read this when
  working with lib/agent-data-plane-config*, lib/datadog-agent/config*, GenericConfiguration,
  schema_overlay.yaml, SalukiConfiguration, DatadogConfiguration, or typed config migrations.
disable-model-invocation: false
---
# /config-system

The architecture, rules, and workflows of the configuration system live in
`docs/development/configuration-system.md`. Read that page in full before making changes, then
follow its workflows and review checklist.

Paths and type names can move. If the page is out of date, tell the user and update it in the same
change.

Known configuration issues that either need to be fixed, or are being tolerated as is, are listed in
`docs/development/configuration-system.md`. That is the place to record bugs and issue for
follow-up.
