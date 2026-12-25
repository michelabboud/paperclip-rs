# Updating the server without stopping agents in their work

An administrator of the instance has the server finish what agents are at, and
begin nothing new:

1. `POST /api/instance/task-drain` with `{}`. With `{"ttlMs": 1800000}` it ends
   by itself after half an hour, should you forget it. The most is a day.
2. `GET /api/instance/task-drain` until both `draining` and `quiescent` are
   `true`. `activeRuns` says how many still work. If `draining` is `false`, it
   ended by itself and new work began: begin again.
3. Stop the server, update it, and start it. It takes up what waited by itself.

`DELETE /api/instance/task-drain` lets work go on without an update.

Meanwhile people work as always. What they give to agents is saved, and the app
says "Waiting for maintenance". Several servers with one database each have to
be told.
