# P52 · A thumb up or down on what an agent wrote

Status: landed 2026-12-25 (867f8a2). Written 2026-12-25. Mode: production. Part of slice W2-15. TS: `POST /issues/:id/feedback-votes`, `services/feedback.ts`.

**Goal.** People say whether a comment or a version of a document by an agent was good, and why not. What was saved could already be read (W2-16),
but nobody could vote.

**Threat sketch.** In TS a vote can send the text, what was said around it, the instructions of the agent and the log of its run to the makers of
Paperclip. A member who does so decides that for everybody. Here nothing leaves the server.

**How.** One vote for each person and text, which the next one replaces (`feedback_votes.rs`). Its record keeps where the text stands and the
first 200 characters without secrets, which now also finds keys of known services that nothing names (`redact_text`). They go when the comment is
deleted. A reason is kept only of a vote against it.

**Decisions.**
- **FV-a** `allowSharing` is read, but nothing is sent or kept for sending: the answer says `sharedWithLabs: false`. Whether and where to send votes
  is for the owner to decide (BACKLOG).
- **FV-b** Only who may change the settings of the server has the question whether to share answered for all, and only with no. In TS the first
  vote of anybody does so.

**Not here (BACKLOG).** Sending, and `GET /feedback-traces/:traceId/bundle`, which is what would be sent.

**Checks.** Tests in `routes_feedback_votes.rs`.
