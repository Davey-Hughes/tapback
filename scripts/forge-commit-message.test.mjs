// Tests for scripts/forge-commit-message.mjs, run as `node --test` (node's own runner, no install).
// The script is driven as a subprocess against a stand-in forge on 127.0.0.1, so what is under test
// is the exit status and the text a workflow log would show. The stand-in wrapper has a width of 20
// rather than 72: the script has to take the width from the wrapper it downloads, and a script
// that carried a 72 of its own would pass the short cases below.
import assert from 'node:assert/strict'
import { execFile } from 'node:child_process'
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { createServer } from 'node:http'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { after, before, beforeEach, describe, test } from 'node:test'
import { fileURLToPath } from 'node:url'

const SCRIPT = fileURLToPath(new URL('./forge-commit-message.mjs', import.meta.url))
const REPO = 'davey/tapback'
const TOKEN = 'test-token'

const WRAPPER = `
export const WIDTH = 20
export const columns = (s) => [...s].length
function wrapLine(line) {
  const out = []
  let cur = ''
  for (const word of line.split(' ')) {
    if (cur !== '' && columns(cur + ' ' + word) > WIDTH) {
      out.push(cur)
      cur = word
    } else {
      cur = cur === '' ? word : cur + ' ' + word
    }
  }
  out.push(cur)
  return out.join('\\n')
}
export function buildMessage({ number, title, description }) {
  const subject = title.trim() + ' (#' + number + ')'
  const body = description.trim().split('\\n').map(wrapLine).join('\\n').trim()
  return {
    subject,
    body,
    message: body === '' ? subject : subject + '\\n\\n' + body,
    subjectTooLong: columns(subject) > WIDTH,
  }
}
`

let server
let forge
let pulls
let requests
let wrapperStatus
let scratch

before(async () => {
  server = createServer((req, res) => {
    requests.push(req.url)
    if (req.url === '/assets/js/wrap-commit.js') {
      res.writeHead(wrapperStatus, { 'content-type': 'text/javascript' })
      res.end(wrapperStatus === 200 ? WRAPPER : 'nope')
      return
    }
    const pull = new RegExp(`^/api/v1/repos/${REPO}/pulls/(\\d+)$`).exec(req.url)
    if (pull === null || req.headers.authorization !== `token ${TOKEN}`) {
      res.writeHead(403).end()
    } else if (!(pull[1] in pulls)) {
      res.writeHead(404).end()
    } else {
      res.writeHead(200, { 'content-type': 'application/json' })
      res.end(JSON.stringify(pulls[pull[1]]))
    }
  })
  server.on('connect', (req, socket) => {
    requests.push(req.url)
    socket.end('HTTP/1.1 502 Bad Gateway\r\nConnection: close\r\nContent-Length: 0\r\n\r\n')
  })
  await new Promise((resolve) => server.listen(0, '127.0.0.1', resolve))
  forge = `http://127.0.0.1:${server.address().port}`
  scratch = mkdtempSync(join(tmpdir(), 'forge-commit-message-test-'))
})

after(() => {
  server.close()
  rmSync(scratch, { recursive: true, force: true })
})

beforeEach(() => {
  pulls = {}
  requests = []
  wrapperStatus = 200
})

function run(args, { env = {}, cwd = scratch } = {}) {
  const base = { PATH: process.env.PATH, FORGE_URL: forge, FORGEJO_REPOSITORY: REPO, FORGEJO_TOKEN: TOKEN }
  return new Promise((resolve) => {
    execFile(process.execPath, [SCRIPT, ...args], { cwd, env: { ...base, ...env } }, (err, stdout, stderr) => {
      resolve({ code: err === null ? 0 : err.code, stdout, stderr })
    })
  })
}

const title = (text, number = '5', extra = {}) => run(['title'], { env: { PR_TITLE: text, PR_NUMBER: number, ...extra } })

describe('title', () => {
  test('passes a subject that fits and reports its width', async () => {
    const r = await title('Fourteen chars!')
    assert.equal(r.code, 0)
    assert.match(r.stdout, /subject is 20 columns/)
  })

  test('fails a subject one column over the width the wrapper reports', async () => {
    const r = await title('Fifteen chars!!!')
    assert.equal(r.code, 1)
    assert.match(r.stderr, /subject is 21 columns, over 20: Fifteen chars!!! \(#5\)/)
  })

  test('measures the draft title without its WIP prefix', async () => {
    for (const prefix of ['WIP: ', '[WIP] ', 'wip: ', '  [wip]']) {
      const r = await title(`${prefix}Fourteen chars!`)
      assert.equal(r.code, 0, prefix)
    }
  })

  test('strips only a leading prefix', async () => {
    const r = await title('Fourteen WIP: ch')
    assert.equal(r.code, 1)
  })

  test('counts code points, not UTF-16 units', async () => {
    const r = await title('😀'.repeat(15))
    assert.equal(r.code, 0)
    assert.match(r.stdout, /subject is 20 columns/)
  })

  test('is an error, not a failed check, without a title or a number', async () => {
    assert.equal((await run(['title'], { env: { PR_NUMBER: '5' } })).code, 2)
    assert.equal((await run(['title'], { env: { PR_TITLE: 'x' } })).code, 2)
  })

  test('is an error when the wrapper cannot be downloaded', async () => {
    wrapperStatus = 500
    const r = await title('Short')
    assert.equal(r.code, 2)
    assert.match(r.stderr, /wrapper download failed: HTTP 500/)
  })

  test('tries the default forge when FORGE_URL is empty', {
    skip: !process.allowedNodeEnvironmentFlags.has('--use-env-proxy') && 'requires --use-env-proxy to avoid contacting the live forge',
  }, async () => {
    const r = await title('Short', '5', {
      FORGE_URL: '',
      NODE_USE_ENV_PROXY: '1',
      HTTPS_PROXY: forge,
      HTTP_PROXY: forge,
    })
    assert.equal(r.code, 2)
    assert.deepEqual(requests, ['forge.daveynet.xyz:443'])
  })

  test('needs no token or checkout', async () => {
    const r = await run(['title'], { env: { PR_TITLE: 'Short', PR_NUMBER: '5', FORGEJO_TOKEN: '' }, cwd: tmpdir() })
    assert.equal(r.code, 0)
  })
})

describe('commits', () => {
  let n = 0

  // Run from a git hook, the environment carries GIT_DIR and GIT_INDEX_FILE, which would point these
  // calls at the repository being committed to rather than the scratch one in `cwd`.
  const env = Object.fromEntries(Object.entries(process.env).filter(([k]) => !k.startsWith('GIT_')))

  function git(repo, ...args) {
    return new Promise((resolve, reject) => {
      const config = ['user.name=t', 'user.email=t@localhost', 'commit.gpgsign=false']
      const flags = config.flatMap((c) => ['-c', c])
      execFile('git', [...flags, ...args], { cwd: repo, env }, (err, stdout) => (err === null ? resolve(stdout.trim()) : reject(err)))
    })
  }

  async function repo() {
    const dir = join(scratch, `repo-${n++}`)
    await git(scratch, 'init', '-q', '-b', 'main', dir)
    await git(dir, 'commit', '-q', '--allow-empty', '-m', 'root')
    return dir
  }

  // `--cleanup=verbatim` and a file, so the commit holds exactly the bytes given.
  async function commit(dir, message) {
    writeFileSync(join(dir, '.msg'), message)
    await git(dir, 'commit', '-q', '--allow-empty', '--cleanup=verbatim', '-F', '.msg')
    return git(dir, 'rev-parse', 'HEAD')
  }

  const check = (dir, before, after) => run(['commits', before, after], { cwd: dir })

  test('passes commits equal to the message their pull request builds', async () => {
    pulls = { 7: { title: 'Add a thing', body: 'one two three four five six\nsecond' } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Add a thing (#7)\n\none two three four\nfive six\nsecond')
    const r = await check(dir, base, head)
    assert.equal(r.code, 0, r.stderr)
    assert.match(r.stdout, /every commit matches its PR/)
  })

  test('builds a bare subject when the pull request has no description', async () => {
    pulls = { 7: { title: 'Add a thing', body: null } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Add a thing (#7)')
    assert.equal((await check(dir, base, head)).code, 0)
  })

  for (const [state, value] of [['unset', undefined], ['empty', '']]) {
    test(`asks about davey/tapback when FORGEJO_REPOSITORY is ${state}`, async () => {
      pulls = { 7: { title: 'Add a thing', body: '' } }
      const dir = await repo()
      const base = await git(dir, 'rev-parse', 'HEAD')
      const head = await commit(dir, 'Add a thing (#7)')
      const r = await run(['commits', base, head], { cwd: dir, env: { FORGEJO_REPOSITORY: value } })
      assert.deepEqual(requests.filter((u) => u.startsWith('/api/')), ['/api/v1/repos/davey/tapback/pulls/7'])
      assert.equal(r.code, 0, r.stderr)
    })
  }

  test('fails an unwrapped body and prints what it should have been', async () => {
    pulls = { 7: { title: 'Add a thing', body: 'one two three four five six' } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Add a thing (#7)\n\none two three four five six')
    const r = await check(dir, base, head)
    assert.equal(r.code, 1)
    assert.match(r.stderr, new RegExp(`${head} \\(#7\\) differs from the message its PR builds`))
    assert.match(r.stderr, /^-one two three four$/m)
    assert.match(r.stderr, /^\+one two three four five six$/m)
  })

  test('fails a message that differs only in its trailing newline', async () => {
    pulls = { 7: { title: 'Add a thing', body: '' } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Add a thing (#7)\n\n')
    assert.equal((await check(dir, base, head)).code, 1)
  })

  test('fails a commit with no pull request number, without asking the forge', async () => {
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Pushed by hand')
    const r = await check(dir, base, head)
    assert.equal(r.code, 1)
    assert.match(r.stderr, new RegExp(`no \\(#N\\): ${head}`))
    assert.equal(requests.filter((u) => u.startsWith('/api/')).length, 0)
  })

  test('reads the number from the end of the subject only', async () => {
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Mention (#7) early\n\nbody (#7)')
    assert.match((await check(dir, base, head)).stderr, /no \(#N\)/)
  })

  test('fails a subject over the width even when the pull request builds the same one', async () => {
    pulls = { 7: { title: 'A title that is too long', body: '' } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'A title that is too long (#7)')
    const r = await check(dir, base, head)
    assert.equal(r.code, 1)
    assert.match(r.stderr, /\(#7\) subject is 29 columns, over 20/)
  })

  test('reports the width of the rebuilt subject, not the actual commit subject', async () => {
    // The forge's title is longer than the actual subject: the error width must come from the rebuilt one.
    pulls = { 7: { title: 'A very long PR title that exceeds', body: '' } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    // Actual commit subject is short (10 cols); rebuilt subject is 38 cols and over-width.
    const head = await commit(dir, 'Short (#7)')
    const r = await check(dir, base, head)
    assert.equal(r.code, 1)
    // Must report 38 (rebuilt), not 10 (actual).
    assert.match(r.stderr, /\(#7\) subject is 38 columns, over 20/)
  })

  test('judges every commit in the range, oldest first, and reports each failure', async () => {
    pulls = { 7: { title: 'First', body: '' }, 8: { title: 'Second', body: '' } }
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const bad = await commit(dir, 'First (#7)\n\nsurprise')
    const good = await commit(dir, 'Second (#8)')
    const alsoBad = await commit(dir, 'Third')
    const r = await check(dir, base, alsoBad)
    assert.equal(r.code, 1)
    assert.match(r.stderr, new RegExp(bad))
    assert.doesNotMatch(r.stderr, new RegExp(`${good} .*differs`))
    assert.match(r.stderr, /no \(#N\)/)
    assert.deepEqual(requests.filter((u) => u.startsWith('/api/')), [
      `/api/v1/repos/${REPO}/pulls/7`,
      `/api/v1/repos/${REPO}/pulls/8`,
    ])
  })

  test('skips a force push: a before that is not an ancestor of after', async () => {
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const old = await commit(dir, 'Old (#7)')
    await git(dir, 'reset', '-q', '--hard', base)
    const rewritten = await commit(dir, 'Rewritten without a number')
    const r = await check(dir, old, rewritten)
    assert.equal(r.code, 0)
    assert.match(r.stdout, /forced or initial push; skipped/)
    assert.equal(requests.length, 0)
  })

  test('skips a force push whose old head this clone never fetched', async () => {
    const dir = await repo()
    const head = await commit(dir, 'Rewritten without a number')
    const r = await check(dir, 'a'.repeat(40), head)
    assert.equal(r.code, 0)
    assert.match(r.stdout, /skipped/)
  })

  test('skips the first push of a branch, whose before is all zeros', async () => {
    const dir = await repo()
    const head = await commit(dir, 'No number')
    const r = await check(dir, '0'.repeat(40), head)
    assert.equal(r.code, 0)
    assert.match(r.stdout, /skipped/)
  })

  // A depth-limited clone can lack `before` after an ordinary push. Read as a forced push, that
  // run would pass without reading a commit.
  test('is an error, not a skip, in a shallow clone', async () => {
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'No number')
    const shallow = join(scratch, `shallow-${n++}`)
    await git(scratch, 'clone', '-q', '--depth', '1', `file://${dir}`, shallow)
    const r = await check(shallow, base, head)
    assert.equal(r.code, 2)
    assert.match(r.stderr, /shallow/)
    assert.doesNotMatch(r.stdout, /skipped/)
  })

  test('is an error, not a skip, outside a git repository', async () => {
    const empty = mkdtempSync(join(scratch, 'empty-'))
    const r = await run(['commits', 'a'.repeat(40), 'b'.repeat(40)], {
      cwd: empty,
      env: { GIT_CEILING_DIRECTORIES: scratch },
    })
    assert.equal(r.code, 2)
    assert.match(r.stderr, /not a git repository/)
    assert.doesNotMatch(r.stdout, /skipped/)
  })

  test('is an error when the pull request cannot be read', async () => {
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Gone (#9)')
    const r = await check(dir, base, head)
    assert.equal(r.code, 2)
    assert.match(r.stderr, new RegExp(`${REPO} PR #9: HTTP 404`))
  })

  test('is an error without a token, since the forge refuses anonymous calls', async () => {
    const dir = await repo()
    const base = await git(dir, 'rev-parse', 'HEAD')
    const head = await commit(dir, 'Add (#7)')
    const r = await run(['commits', base, head], { cwd: dir, env: { FORGEJO_TOKEN: '' } })
    assert.equal(r.code, 2)
    assert.match(r.stderr, /FORGEJO_TOKEN is not set/)
  })

  test('is an error without both ends of the range', async () => {
    const r = await run(['commits', 'abc'])
    assert.equal(r.code, 2)
    assert.match(r.stderr, /usage: commits <before> <after>/)
  })
})

test('an unknown mode is an error', async () => {
  const r = await run(['squash'])
  assert.equal(r.code, 2)
  assert.match(r.stderr, /usage:/)
})
