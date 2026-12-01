# Knot → AT Protocol Push: Not Needed

## Finding

The knot does not push to AT Protocol, and nothing in the system requires it to.

## Data Flow

```
Knot /events WS (GitRefUpdate)
  → Spindle (knotmirror/knotstream/slurper.go) subscribes, triggers pipeline runs
  → Spindle writes PipelineStatus to its own SQLite (spindle/db/events.go)
  → Spindle /events WS streams PipelineStatus JSON
  → Appview (appview/state/spindlestream.go) subscribes and ingests into appview DB
```

## Key Points

- `tangled.PipelineStatus` is the shape of the spindle's WebSocket event payload. It is AT Protocol lexicon-shaped JSON but is never written to a PDS. The spindle streams it directly over its own `/events` endpoint.
- The knot has no AT Protocol write code (`PutRecord`, `CreateRecord`, etc. are absent). It is purely a git server that emits `GitRefUpdate` events on its WebSocket.
- The appview ingests pipeline status via `SpindleSource`, not `KnotSource` — pipeline status flows appview ← spindle, never appview ← knot directly.
- The AT Protocol layer (user PDS) is only involved for membership/repo records (`SpindleMember`, `Repo`, `RepoCollaborator`), which users write themselves.

## Conclusion

No AT Protocol push from the knot is needed. The spindle is the event authority for pipeline status — it owns that data and streams it over its own WebSocket. Confirmed by code inspection; no further testing required.
