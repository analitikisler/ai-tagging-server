// Runs deploy/cloud-run.sh against a stand-in for gcloud that records what it
// is asked and answers from a few switches, so the commands the script would
// run can be read without a Google Cloud project.
//
//   node --test deploy/cloud-run.test.mjs
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const SCRIPT = join(dirname(fileURLToPath(import.meta.url)), 'cloud-run.sh');
const URL = 'https://tagging-server-abc123-ey.a.run.app';
const SCHEDULER = 'tagging-server-scheduler@my-project.iam.gserviceaccount.com';

// One line of the log per call, its arguments separated by tabs.
const GCLOUD = `#!/usr/bin/env bash
printf '%s' "$1" >> "$STUB_LOG"; shift
for a in "$@"; do printf '\\t%s' "$a" >> "$STUB_LOG"; done
printf '\\n' >> "$STUB_LOG"
all=" $(tail -n 1 "$STUB_LOG" | tr '\\t' ' ') "
case "$all" in
  *" run services describe "*) echo "${URL}" ;;
  *" scheduler jobs describe "*"httpTarget.headers.Authorization"*) printf '%s' "\${STUB_JOB_HEADER:-}" ;;
  *" scheduler jobs describe "*) [ "\${STUB_JOB_EXISTS:-0}" = 1 ] || exit 1 ;;
  *" iam service-accounts describe "*) [ "\${STUB_ACCOUNTS_EXIST:-0}" = 1 ] || exit 1 ;;
  *" secrets describe "*"-check-token "*) [ "\${STUB_CHECK_TOKEN_EXISTS:-0}" = 1 ] || exit 1 ;;
  *" secrets describe "*"-slack-webhook-url "*) exit 1 ;;
  *" secrets versions access "*) printf 'value-of-a-secret' ;;
esac
exit 0
`;

/** Runs the script; returns what it printed and each gcloud call as its arguments. */
function deploy(env) {
  const dir = mkdtempSync(join(tmpdir(), 'cloud-run-test-'));
  try {
    const log = join(dir, 'calls.log');
    writeFileSync(log, '');
    for (const name of ['gcloud', 'bq']) {
      writeFileSync(join(dir, name), GCLOUD);
      chmodSync(join(dir, name), 0o755);
    }
    const run = spawnSync('bash', [SCRIPT], {
      encoding: 'utf8',
      env: {
        PATH: `${dir}:${process.env.PATH}`,
        HOME: dir,
        STUB_LOG: log,
        PROJECT_ID: 'my-project',
        SCRIPT_IDS: 'GTM-ABC1234,G-ABC1234567',
        ...env,
      },
    });
    const calls = readFileSync(log, 'utf8').split('\n').filter(Boolean).map((line) => line.split('\t'));
    return { status: run.status, stdout: run.stdout, stderr: run.stderr, calls };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

const starts = (call, ...words) => words.every((w, i) => call[i] === w);
const find = (calls, ...words) => calls.filter((c) => starts(c, ...words));
/** The value that follows a flag in a call. */
const flag = (call, name) => (call.includes(name) ? call[call.indexOf(name) + 1] : undefined);

test('a new alert job is signed as its own account and holds no token', () => {
  const r = deploy({ INTEGRATIONS_BUCKET: 'my-bucket' });
  assert.equal(r.status, 0, r.stderr);

  // The scheduler's account is made, and given nothing.
  assert.equal(find(r.calls, 'iam', 'service-accounts', 'create', 'tagging-server-scheduler').length, 1);
  for (const call of r.calls.filter((c) => c.includes('add-iam-policy-binding'))) {
    assert.ok(!call.join(' ').includes(SCHEDULER), `a role for the scheduler's account: ${call.join(' ')}`);
  }

  // The job: created with Google's signature for that account and this service, and no header.
  const [job] = find(r.calls, 'scheduler', 'jobs', 'create', 'http', 'tagging-server-alerts');
  assert.ok(job, 'the job is created');
  assert.equal(flag(job, '--oidc-service-account-email'), SCHEDULER);
  assert.equal(flag(job, '--oidc-token-audience'), URL);
  assert.equal(flag(job, '--uri'), `${URL}/admin/api/alerts/check`);
  assert.equal(flag(job, '--http-method'), 'POST');
  assert.ok(!job.some((a) => /headers/.test(a)), job.join(' '));
  assert.equal(find(r.calls, 'scheduler', 'jobs', 'update').length, 0);

  // The server is told whose word to take, and for which audience: the same two values.
  const [update] = find(r.calls, 'run', 'services', 'update', 'tagging-server');
  const vars = flag(update, '--update-env-vars').split(',');
  assert.ok(vars.includes(`CHECK_SERVICE_ACCOUNT=${SCHEDULER}`), vars.join(' '));
  assert.ok(vars.includes(`CHECK_AUDIENCE=${URL}`), vars.join(' '));
  assert.ok(vars.includes(`ADMIN_URL=${URL}/admin`), vars.join(' '));

  // No check token anywhere: not made, not read, not given to the service, not in a command line.
  // (Asking whether the old secret or an old header is still there is not using either.)
  const asks = (c) => starts(c, 'secrets', 'describe') || starts(c, 'scheduler', 'jobs', 'describe');
  const everything = r.calls.filter((c) => !asks(c)).map((c) => c.join(' ')).join('\n');
  assert.ok(!/check-token|CHECK_TOKEN|Authorization|Bearer|value-of-a-secret/.test(everything), everything);
  assert.equal(find(r.calls, 'secrets', 'versions', 'access').length, 0);
  const [run] = find(r.calls, 'run', 'deploy', 'tagging-server');
  assert.equal(flag(run, '--set-secrets'), 'PROXY_SECRET=tagging-server-proxy-secret:latest,DEBUG_TOKEN=tagging-server-debug-token:latest,ADMIN_TOKEN=tagging-server-admin-token:latest');
  // The first revision starts without either setting, rather than with one of the two.
  assert.ok(!/CHECK_/.test(flag(run, '--set-env-vars')), flag(run, '--set-env-vars'));
  assert.match(r.stdout, /signed as tagging-server-scheduler@my-project/);
  assert.ok(!/no longer used/.test(r.stdout));
});

test('a job from an earlier version loses the token it carried', () => {
  const r = deploy({ TENANTS_BUCKET: 'my-bucket', SCRIPT_IDS: '', STUB_JOB_EXISTS: '1', STUB_ACCOUNTS_EXIST: '1', STUB_CHECK_TOKEN_EXISTS: '1' });
  assert.equal(r.status, 0, r.stderr);
  assert.equal(find(r.calls, 'iam', 'service-accounts', 'create').length, 0);
  assert.equal(find(r.calls, 'scheduler', 'jobs', 'create').length, 0);
  const [job] = find(r.calls, 'scheduler', 'jobs', 'update', 'http', 'tagging-server-alerts');
  assert.ok(job, 'the job is updated');
  assert.equal(flag(job, '--oidc-service-account-email'), SCHEDULER);
  assert.equal(flag(job, '--oidc-token-audience'), URL);
  assert.ok(job.includes('--clear-headers'), job.join(' '));
  assert.ok(!job.some((a) => /^--(update|remove)-headers$/.test(a)), job.join(' '));
  // The old secret is never read; the script says how to remove it.
  assert.equal(find(r.calls, 'secrets', 'versions', 'access').length, 0);
  assert.match(r.stdout, /gcloud secrets delete tagging-server-check-token --project my-project/);
  assert.equal(r.stderr.includes('still carries a token'), false);
});

test('a job that kept its header is reported', () => {
  const r = deploy({ INTEGRATIONS_BUCKET: 'my-bucket', STUB_JOB_EXISTS: '1', STUB_JOB_HEADER: 'Bearer 0123456789abcdef' });
  assert.equal(r.status, 0, r.stderr);
  assert.match(r.stderr, /warning: the job tagging-server-alerts still carries a token in its headers/);
  assert.ok(!r.stdout.includes('0123456789abcdef') && !r.stderr.includes('0123456789abcdef'));
});

test('without a bucket there is no console, so no job and no account', () => {
  const r = deploy({});
  assert.equal(r.status, 0, r.stderr);
  assert.equal(find(r.calls, 'scheduler', 'jobs').length, 0);
  assert.equal(find(r.calls, 'iam', 'service-accounts', 'create', 'tagging-server-scheduler').length, 0);
  assert.ok(!r.calls.some((c) => c.join(' ').includes('CHECK_')));
});
