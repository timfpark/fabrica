---
title: Many loop engineers are missing the most important parts of the loop
description: Coding agent loops need production feedback and the ability to remove features, not just ship new ones, to connect work with actual outcomes
author: Jon Williams
ms.date: 2026-12-04
ms.topic: reference
keywords:
  - loop engineering
  - coding agents
  - production feedback
  - feature removal
  - software factories
estimated_reading_time: 2
---

* **Date:** 2026-12-04
* **Author:** Jon Williams
* **Source:** [jonathannen.com](https://jonathannen.com/missing-parts-of-the-loop/)

---

We’re all building software factories now. And we’re all loop engineering. This is a really important unlock as loop engineering represents a shift from a SDLC that’s hands-on centric to one that is agent-first. It’s a necessary step to moving to semi and fully autonomous software delivery.

My question: Is it possible one of your agentic loops *removes* code? Deprecates a feature? Performs a refactor, removes a TODO? If that’s not the case, your loop is incomplete.

I’m observing: Many engineers adopting loops are focused on only one “half” of the loop. They’re shipping new features, but never seeing how it lands in production. Engineers have, naturally, *agentified* the part of their day they know best.

But a new feature that’s landed without feedback is an open loop. You can tolerate quite a few open loops, but at a certain stage they start to collapse on themselves. The features ship and the value is never realized. If you’re shipping like crazy and ending the day tired, you might be in this category.

![A loop drawn in two halves around a horizontal line. Below the line an arrow labeled ship runs across to a star. Above it an arrow labeled measure, marked with ruler ticks, runs from the star back to the start.](https://jonathannen.com/images/2026-12-04-missing-parts-of-the-loop-loop-light.png)

The ultimate is you tie the loops to “value.” Or simply, revenue. That’s a long bow to draw and often it’s a black art to really do this well. For me, it’s easy enough to start simple. Pick measures you’re confident in (usage, bugs) and anchor there. As that feedback flows it becomes easier to layer in more sophistication.

(1) **The testing loop**. Is it landing with actual users? Any indicator will do: real usage, data, logs, whatever it is. A handy example at [Pyn](https://www.pyn.ai) is the agent we gave [access to PostHog session recordings](https://jonathannen.com/codebase-is-the-harness/), which diagnoses and fixes what it sees. After a fix, the agents can assess whether it was successful and change their own instructions to suit.

(2) **Removing a feature**. Could a loop *remove* or *deprecate* a feature?[^1]

Connecting the loop with an actual outcome is the unlock.

## FOOTNOTES

[^1]: I raised this in March. [Spin the Bottle Neck](https://jonathannen.com/spin-the-bottle/) says that dropping the backlog "can equally apply to *removing features*".
