# M01-07 IPC: revised design and unfinished implementation

WO11 records the maintainer-approved replacement of the former HKCU registry
rendezvous by session-local, pagefile-backed named shared memory. This is a
design revision, not an implemented or validated IPC service. M01-07 AC01 and
AC02 remain unchanged and unpassed. The old private registry draft is retained
as an uncompiled historical work-in-progress file; it is not the new design.

The existing protocol, HMAC, versioned record, PipeOwner, DPAPI and token
identity helpers remain. `shared_frame` defines only a bounded envelope and
validates the existing record; it creates no OS object, carries no authority,
and does not establish synchronization, freshness, DPAPI provenance or trust.
WO52 implements a test-only discovery publication candidate. Publication is
compiled only for tests until it can be bound to the actual database and pipe
guards. Its protected
Owner Rights DACL grants exactly `0x00020004` to named mapping opens and
`0x00120000` to named event opens. The server creates both objects exclusively,
validates their security descriptors, writes a canonical DPAPI-protected frame,
opens and checks the retained read-only and wait-only handles, unmaps the writable
view, drops the creator mapping handle, and signals the event using the creator
event handle before dropping it. A client retains both checked handles, waits
with a bound and copies a fixed bounded mapping into private memory for strict
record validation. A separate `NtQueryObject` access query checks handle rights;
the DACL check alone does not establish a handle's granted rights.

This source is not compiled or runtime tested. It relies on creator handles
having the access needed despite the restrictive DACL, and on the local SDK's
`NtQueryObject` contract. Client event type and actual peer identity are not
verified. Discovery does not authenticate a peer or authorize dispatch. It does
not protect against privileged processes, same-user process manipulation or
handle duplication. No production endpoint may use these primitives.

WO54 extends the first-instance pipe anchor with checks that the actual pipe
client and server process IDs match the current live process. The initial local
counterpart and both PID queries must succeed before the anchor is returned;
this remains subject to Windows validation and is not same-user isolation.
Up to four borrowed instance handles each support overlapped acceptance,
unauthenticated connection, disconnection and rearming. A pending acceptance
keeps its pipe, event and OVERLAPPED storage; timeout requests cancellation and
leaves the operation pending until completion is polled. WO55 transfers a
dropped pending slot to its owner, where it remains observable and counts toward
the four-slot limit. Explicit shutdown prevents new work and reports live and
pending slots; nonblocking drain releases only operations whose completion is
established. Cancellation failures are reported and can be retried explicitly.
If the owner itself is dropped with unresolved operations, a final safety
fallback still leaks those resources rather than freeing kernel-referenced
memory. There is no hard cleanup deadline and callers must retain the owner
until drain completes. No application transport or dispatch is activated.

Test-only discovery publication now requires an initialized `PipeOwner` whose
captured generation, session and endpoint match the publication. The published
discovery borrows that owner for its lifetime. This does not establish database
ownership, and production publication remains disabled pending the compound
ownership integration.
A test-only path opens a local pipe named from a verified discovery record; it
does not validate the connected peer or authorize dispatch. It uses a single
`CreateFileW` call without retries, which cannot currently be interrupted to
enforce an absolute connection deadline. WO56 adds one owned overlapped framed
read or write per server slot, and an equivalent test-only client path. Each
pending operation retains its event, OVERLAPPED and buffer until completion;
abandoned operations move to a bounded owner for nonblocking drain. The frame
header is validated before allocating the body, and a single absolute deadline
covers partial header and payload transfers. Unexpected completion results
remain retained. Dropping either owner with unresolved operations still invokes
the existing memory-safety retention fallback; no hard cleanup deadline or
global leak bound is claimed. The client owner and its connection path remain
test-only. No message is dispatched by the transport. Connected peer token
validation and complete four-client servicing remain open.
Each connection permits one message operation with at most 16,388 bytes of
owned frame buffer; successful reads temporarily allocate a second payload copy
of at most 16,384 bytes. The server counts live and retained work against four
slots. Each test-only client owner also limits live and retained connections to
four, but no process-wide client-owner limit is implemented. These are source
bounds, not measured resource or cleanup evidence.
The implementation makes no claim that the anchor or the requested access is
effective until independently reviewed and practically validated on Windows.

WO57 adds token-user and enabled logon-SID comparison for observed primary
process tokens. The test-only connected client can query the pipe's server PID,
open and retain a process handle, inspect its token, check liveness and repeat
the pipe PID query within an absolute deadline. This is only an observation:
PID reuse between queries and process opening is not excluded, and a repeated
PID is not an atomic connection-to-process binding. The result grants no peer
verification, authentication or dispatch authority and borrows the connection.
Synchronous Windows calls cannot be guaranteed to return within the deadline.

WO58 adds a synchronous client-token inspection candidate and a non-Send
restoration guard. The guard calls `RevertToSelf` on all exits, including unwind,
and calls non-returning `std::process::abort` if restoration fails after this
code's successful pipe impersonation. This implementation is unreachable by
safe callers: its required Core execution-context capability deliberately has no
constructible value. The library still lacks an enforceable Core-only context;
Core lifecycle integration must supply an independently reviewed capability
before invocation can be enabled. The last-read marker and exclusive slot borrow
do not yet establish a typed authentication-exchange binding or detect every
remote disconnect. No result authorizes dispatch.

The client pipe open uses `SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION`
with overlapped I/O; no delegation or broader impersonation level is requested.
The SDK declarations identify these levels, but their compatibility with the
intended pipe impersonation and token query has not been practically tested.
Restoration-failure behavior must only be tested in a separately authorized,
isolated Core subprocess, never by injecting a public fail-fast bypass or
triggering termination inside the ordinary test runner.

WO59 adds a strictly framed, consuming state-machine candidate for hello, server
challenge, client proof and domain-separated server finish. Its proofs bind the
protocol version, generation, session, endpoint, canonical record hash and both
nonces. The finish is distinct from the initial server proof. `CryptoComplete`
represents only this MAC exchange and grants no OS identity or dispatch rights.
A test-only server integration requires the real `VerifiedClient` guard, checks
the exact previously read hello and actual publication/pipe association, then
rechecks the actual client token after the proof read. This path remains
unreachable until the sealed Core execution context is integrated; no synthetic
identity can make it reachable. The test-only client exchange re-reads the held
discovery pair, checks the connected pipe descriptor, retains and rechecks the
observed server process/token, compares a supplied trusted supervisor child
handle if present, unprotects the generation key and performs the exchange. Its
completion still grants no dispatch rights. Real supervisor-handle plumbing,
production publication, and independently reviewed Core context remain blockers;
no production client session or dispatch is enabled.

Under approved Option A, process/PID, live handle, primary-token, user SID,
logon SID and applicable descriptor checks remain required observations, not
atomic server-process identity proof. A trusted supervisor child handle must be
compared when available, while its absence during UI reconnection is not alone
disqualifying. HMAC proves possession of a generation key, not a unique binary
or isolation from arbitrary same-user processes; user-scoped DPAPI does not give
exclusive ADM key authority. This source has not been compiled or executed.

## Required shared-memory design

The core must hold the actual database lock and exclusive pipe owner throughout
publication and service. Bind any future publication capability to the actual
lifetimes of both guards; a boolean or naming convention is not proof. The
existing process keeps the database lock as a local file guard, and PipeOwner
is not integrated with it: that coupling remains to be implemented and reviewed.

Use a pagefile-backed mapping under the Windows `Local\` namespace, selected
for the actual logon session and user identity, not a caller-supplied identity.
Create with explicit protected DACL, capture the API last-error immediately,
and reject ERROR_ALREADY_EXISTS without mapping or modifying the returned
object. Fail closed on every other failure. The client only opens an existing
object for read and security inspection, verifies actual owner, protected DACL,
all ACE types, flags, rights and intended user and logon SIDs via its handle,
and rejects unrecognized security state. Check object type and session as
needed; inherited, null or otherwise unexpected ACLs are not accepted. There
are no safe fallback names or automatic repairs. A same-user unrestricted
process is outside the claimed isolation boundary.

Map bounded space and publish one fully validated versioned record containing
a DPAPI-protected key. The writer must finish the complete frame before a
separately verified, initially nonsignaled manual-reset ready event signals
completion. The event needs its own exclusive creation, restrictive DACL,
handle-based verification and read/wait-only client access. A timeout or
writer crash before signaling fails closed. The record must remain immutable
after signaling; the writer relinquishes writable views and must retain no
accessible write capability before any client trusts publication. A client
copies only after the verified readiness condition into a private bounded
buffer and validates the whole frame. A signal by itself is not proof of
authenticity, pairing, freshness or endpoint identity.

A candidate pairing rule is to create both names exclusively and retain both
handles together for the entire server lifetime; a client opens and retains
both before waiting or reading. A retained old mapping or event then blocks a
new server from creating the complete pair. If either creation fails, the
new server closes its own partial resources and never publishes. This needs
careful review and Windows tests for concurrent starts, partial creation,
crashes, old views and type/name collisions; it does not authenticate a peer.

**WO36 design review:** WO37 reports that independent design review permits
implementation within the approved design. It does not approve an implemented
candidate or activate a production endpoint. Two separately named objects have independent
lifetimes. Stale mapping or event handles can survive a server exit. Exclusive
creation of both must fail closed on collisions, and teardown cannot assume
both disappear together. Binding the *same generation* of verified mapping,
event, actual pipe and database owner, including race-free client discovery and
first trust, is not yet implemented. In particular, a
generation value read from the mapping cannot itself authenticate that mapping
or its event. The implemented candidate must bind these resources and undergo
independent review and practical Windows validation before production use.
Stale clients must fail peer
authentication rather than use a new generation with old key material. Handle
and view RAII must unmap/close once; Windows releases named objects only after
all references, including other processes' handles and views, are gone. No
registry cleanup or record rewriting is part of this design.

The pipe must remain local, verify the actual client token and session, and
authenticate both sides with role- and session-bound fresh HMAC challenges.
Possession of the DPAPI-protected key proves neither executable identity nor
a defense against unrestricted processes of the same Windows user. No secrecy
or availability against such processes is claimed. Transport, endpoint
authorization, deadlines, size and concurrency limits, replay handling and
lifecycle are not fully integrated or verified. The v2 proof primitive binds the
protocol version, generation, session, endpoint, canonical record hash, both
nonces and the proof role; the bounded framing and proof helpers do not provide
transport deadlines, OS peer authorization, or a running endpoint. Canonical
record validation rejects alternate JSON encodings before hashing the exact
record bytes. None of these additions has been practically validated.

## Evidence plan, not test results

Before execution, authorize the environment and record the exact source,
candidate and target revisions, worktree, policy and test baselines, OS,
architecture, toolchain and dependency versions, identities and token rights.
Record each command, native exit status, discovered and executed test counts,
passed, failed and skipped counts, and preserve original stdout and stderr in
authorized private storage. Record artifact and protected-input hashes before
and after, process and descendant termination, unconfirmed cleanup, failures,
retries and their budget. Publish only sanitized summaries. Zero required tests,
skipped mandatory tests, inconclusive results and failed commands are not passes.

Platform-independent tests must exercise strict JSON-RPC parsing and allowlist,
frame limits before allocation, role/session/nonce binding, replay, invalid
proofs, timeout and incomplete-input handling, bounded concurrency, secret
non-disclosure, and existing core lifecycle regressions. They cannot establish
Windows OS boundaries. Real Windows tests must separately exercise an authorized
round trip, denial by ACL and by authentication, actual token and session
checks, pipe squatting and fake servers, malformed and incomplete messages,
deadlines, cleanup, startup failure, shutdown and restart. Include a distinct
unprivileged identity and synthetic credentials. Record any limitations and
obtain independent review and the applicable human acceptance before integration.
