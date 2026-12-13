# 0002 — A lease decides who owns a running execution

Date: 2026-12-13. Status: accepted (checkpoint/0.1.47).

## Context

A heartbeat run owns its issue's checkout while an adapter works. Pausing and cancelling issue trees made two
questions matter: when may a replacement run start, and what happens when the server that started a run dies.

The first design released a checkout only after proving through the operating system that every process of the run
had exited. Three review rounds each found new gaps in it: missing launch records, zombie processes, background
helpers that outlive a normal finish, and process groups that cannot be seen from another container.

## Decision

Admission writes a random id of the server process and a 60-second lease on the run. The server renews it every 10
seconds until the result is stored. The return of the adapter ends the execution: result, wake status and checkout
release commit together. The adapter stops what it started before it returns from a cancellation, timeout or failure.
When a server dies, its lease runs out and any server may recover the run. Recovery waits only while the recorded
process leader, matched by its start time, is still alive on the same machine.

## Alternatives rejected

- **Prove that every process exited.** Not provable across containers, and it stranded finished work.
- **Start the command inside the database transaction.** It removes the gap between the pause check and the start,
  but a slow start then blocks every other SQLite writer.
- **Keep the one-hour stale cutoff.** Simple, but a crash blocks an issue for an hour, and runs longer than an hour
  are marked failed while they work.

This follows the upstream lease (`server/src/services/legacy-controller-lease.ts`).

## Consequences

- A crashed server's issues recover in about a minute. Runs may last longer than an hour.
- A pause that commits in the moment before a command starts lets it start, then stops it.
- A server suspended for more than a minute, such as a sleeping laptop, loses its runs; their cost is still recorded.
- A process left by a crashed server in another container can overlap its replacement.
- An operator's force-release does not stop the running execution, as upstream.

The full rule is in `docs/plans/2026-12-13-phase44-tree-control-contract.md`.
