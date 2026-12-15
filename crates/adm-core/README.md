# Core foundation

The core owns local SQLite storage and persistent event processing. Run
`adm-core supervise DATABASE` as an independent process; it starts and monitors
one `serve DATABASE` child. The argument-free command prints the foundation
message and exits. No network control endpoint is provided.

The core storage API keeps non-secret application preferences: interface mode
(Standard by default) and application language (English by default). Updates
replace the complete validated settings object and atomically append an event
and outbox entry. Missing settings use defaults; invalid persisted settings are
reported as errors. A separate optional opaque UUID credential reference is
stored independently; it defaults to absent and is never included in events.
It is not a credential store, resolver, authentication mechanism, account
scope, access control or revocation mechanism; those belong to M02-04. These
preferences are not yet wired to the desktop interface.

The child locks the database before opening storage and sends readiness only
after initialization. The supervisor waits up to five seconds for readiness;
a missing or invalid signal, early exit, or timeout is reported as a startup
failure. On timeout the supervisor closes the private stdin channel, requests
termination and polls for up to five seconds, reporting if termination cannot
be confirmed. It never restarts automatically.

The supervisor accepts `shutdown` followed by a newline, or EOF, on its own
stdin. It forwards shutdown through the child's private stdin pipe. EOF on that
pipe also causes controlled shutdown. Storage closes before the lock is released.
The supervisor reports abnormal exit and limits shutdown waiting; a forced kill
cannot promise cleanup of arbitrary descendants.

Database paths must name a file in an existing directory. Existing database
paths and parent directories are canonicalized; a persistent adjacent `.lock`
file is locked exclusively and is never deleted as stale. Different hardlinks
to the same database can produce different lock files and are unsupported.
Replacing or removing the lock file while running also defeats this protection;
the lock is not an isolation boundary against a same-user adversary.

After restart the local consumer replays stored events in sequence using its
persistent deduplication records. This is local recovery, not a guarantee of
external effects or arbitrary crash recovery. The desktop GUI, authenticated
IPC, process-tree containment and security isolation require separate work and
validation.
