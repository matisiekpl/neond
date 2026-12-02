# Startup

When you start the neond container, it boots in a fixed order. Most of the
time you don't need to think about it — but when something goes wrong on
launch, knowing the order tells you where to look.

## What happens

1. Configuration is read from environment variables. `SERVER_SECRET` is
   required and is **permanent** — the first value used is baked into the
   data directory. Changing it later invalidates every token and password.
2. A preflight check verifies internal ports are free and that there is at
   least 3 GB of free disk. If S3 is configured, it verifies the bucket is
   reachable. Any failure here is loud and boot stops before anything is
   started.
3. A **lockfile** is acquired. See below.
4. The embedded Postgres servers used internally by neond are initialised on
   first boot. On subsequent boots they are reused, unless S3 backups exist
   and the local copies are missing — in that case they are automatically
   restored from S3 before continuing.
5. Pending schema migrations apply.
6. Any branch imports that were interrupted by a previous shutdown are
   marked as **failed**. They are not resumed.
7. The HTTP API binds to `PORT` (default 3000). The container is considered
   healthy once `GET /api/auth/setup` answers 200.

A healthy boot takes roughly 10–30 seconds on a warm data directory, and up
to a couple of minutes on first boot or after an S3 restore. The compose
example in the README uses `start_period: 5m` for exactly this reason.

## The lockfile

neond is a **single-writer system**. Only one neond process is allowed to use
a given data directory at a time. This is enforced with a lease:

- neond holds an exclusive `flock` on the `.lock` file inside the data
  directory. The kernel releases it when the process exits, including after
  `kill -9` or power loss. The file itself stays on disk and blocks nothing.
- If S3 is configured, neond also holds the `control-plane/.lock` object in
  the bucket and rewrites it every 60 seconds.
- A clean shutdown releases both.

A second container started against the same data directory or the same S3
bucket refuses to boot with a `lease already held` error. Running two neond
instances against the same data corrupts it.

### After a hard kill

After a host crash, OOM kill, `docker kill`, `kill -9` or power loss, the
local lock is free as soon as the process is gone.

The S3 lease object stays in the bucket. On the next start neond watches it
for 5 minutes. If nobody renews it in that time, neond takes it over and
boots. If it is renewed, another instance is alive and neond refuses to boot.

If another instance takes the S3 lease over while neond is running (for
example after neond lost access to S3 for longer than 4 minutes), neond
shuts itself down.

Every renewal overwrites the lease object, which is one PUT request per
minute. On a bucket with versioning enabled each renewal also leaves a
noncurrent version behind. A lifecycle rule with
`NoncurrentVersionExpiration` on the `control-plane/.lock` prefix removes
them.

## Warnings

- `SERVER_SECRET` cannot be rotated. Choose it once.
- A preflight failure means nothing has started — the data directory is
  untouched and safe to retry against.
- Healthcheck failures during the first few minutes after launch are normal;
  the container takes a moment to bring everything up.
- Imports interrupted by a restart are not resumed. Delete the failed branch
  and re-import.
- Running two neond containers against the same data directory is the
  fastest way to corrupt a deployment. The lockfile is there to stop you —
  don't bypass it casually.
