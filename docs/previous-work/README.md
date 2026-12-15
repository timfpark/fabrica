---
title: Previous Work
description: Reference collection of prior art and production case studies on autonomous coding agents and software factories
author: Tim Park
ms.date: 2026-12-10
ms.topic: reference
keywords:
  - previous work
  - prior art
  - software factory
  - coding agents
  - case studies
estimated_reading_time: 2
---

## Purpose

Reference notes and archived articles on production autonomous coding agents and AI software factories inform Fabrica's architecture, stage contracts, review gates, and safety boundaries. Consult these case studies when evaluating orchestration patterns, agent isolation, quality gates, or human-in-the-loop governance.

> [!NOTE]
> Keep any internal or confidential reference materials excluded from public repositories and verify draft figures against primary sources before quoting numbers.

## Documents

| Document                                                                                                                                         | Source                                    | Date       | Key themes                                                                                                                                                                 |
|--------------------------------------------------------------------------------------------------------------------------------------------------|-------------------------------------------|------------|----------------------------------------------------------------------------------------------------------------------------------------------------------------------------|
| [Agents and Directory Structure](./agents_and_directory_structure.md)                                                                            | jonathannen.com (Jon Williams)            | 2026-11-26 | Domain-centric apps, clear agent lanes, fewer merge conflicts, package navigation, gold templates, separate refactoring loops                                              |
| [Harness Engineering: Leveraging Codex in an Agent-First World](./harness_engineering.md)                                                        | OpenAI Engineering (Ryan Lopopolo)        | 2026-02-11 | Map-not-manual `AGENTS.md`, repository-local knowledge store, mechanical architecture/taste invariants, per-worktree observability/UI legibility, continuous cleanup loops |
| [Helix: The Internal Tool Powering Our Shopify App's Native Migration](./helix_the_internal_tool_powering_our_shopify_app_s_native_migration.md) | Shopify Engineering Blog (Talha Naqvi)    | 2026-09-21 | Small reviewable checkpoints, four sequential quality gates (CLI behavior tests, multimodal UI diffing, dual adversarial reviews, engineer memory loop)                    |
| [Introducing Replit Missions](./introducing_replit_missions.md)                                                                                  | Replit Blog (The Replit Team)             | 2026-11-17 | Coordinated agent swarms, Mission Contract budgets and approval boundaries, parallel exploration, independent AI judge against measurable success criteria                 |
| [Many loop engineers are missing the most important parts of the loop](./missing_parts_of_the_loop.md)                                           | jonathannen.com (Jon Williams)            | 2026-12-04 | Production feedback, usage and bug metrics, session-recording agents, feature removal and deprecation, outcome-driven loops                                                |
| [Minions: Stripe's One-Shot, End-to-End Coding Agents (Part 1)](./minions_stripe_s_one_shot_end_to_end_coding_agents.md)                         | Stripe Dot Dev Blog (Alistair Gray)       | 2026-02-09 | Unattended one-shot agents invoked from Slack and internal tools, isolated pre-warmed devboxes, subdirectory rules, Toolshed MCP, shift-left lints, capped CI retries      |
| [Minions: Stripe's One-Shot, End-to-End Coding Agents (Part 2)](./minions_stripe_s_one_shot_end_to_end_coding_agents_part_2.md)                  | Stripe Dot Dev Blog (Alistair Gray)       | 2026-02-19 | Blueprints mixing deterministic nodes and agent loops, hot-and-ready devboxes, customized goose harness, curated MCP toolsets, bounded local and CI iteration              |
| [Principles of Loop Engineering](./principles_of_loop_engineering.md)                                                                            | jonathannen.com (Jon Williams)            | 2026-12-14 | Backpressure, single-purpose loops, production feedback, repository-local harnesses, subtractive maintenance, independent supervision, stop triggers and kill switches     |

## Recurring patterns across case studies

* Enforce safety and required steps in deterministic tooling rather than relying on prompt instructions alone.
* Isolate agent execution environments from production systems and personal credentials so unattended runs have a bounded blast radius.
* Pair fast local verification with strict automated review gates (such as adversarial or cross-model review) before consuming human reviewer attention.
* Cap automated retry loops and structure human escalation around explicit high-stakes decisions rather than open-ended supervision.
* Maintain clear, scoped repository documentation and architecture conventions so agents and automated reviewers share an enforceable standard.
