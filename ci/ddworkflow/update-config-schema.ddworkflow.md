---
name: Update config schema
description: Update the vendored Datadog Agent configuration schema.
team: agent-data-plane
schedule:
  - cron: "CRON_TZ=Europe/Madrid 0 1 * * 5"    # Fridays at 1:00 AM Madrid time
repo: DataDog/saluki
branch: main
pull_request: draft
model: claude-sonnet
notifications:
  slack:
    channel: "#agent-data-plane"
    # DataDog/saluki is public, so Bits Code does not open the PR itself and `pr_created` does not
    # fire. `session_completed` posts the agent's summary and a link to the session.
    on: [session_completed, session_failed]
---
TODO
