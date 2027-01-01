// A disposable OpenID provider for debug builds. All requests stay on loopback.
import { createHash, generateKeyPairSync, randomUUID, sign } from 'node:crypto'
import { once } from 'node:events'
import { writeFile } from 'node:fs/promises'
import { createServer, type Server } from 'node:http'
import { join } from 'node:path'

async function listen(server: Server) {
  server.listen(0, '127.0.0.1')
  await once(server, 'listening')
  const address = server.address()
  if (!address || typeof address === 'string') throw Error('Missing test port')
  return address.port
}

function encoded(value: object) {
  return Buffer.from(JSON.stringify(value)).toString('base64url')
}

export async function oidcFixture(dir: string, studio?: string) {
  const secret = randomUUID()
  const secretFile = join(dir, 'test-oidc-secret')
  await writeFile(secretFile, secret, { mode: 0o600 })
  const { publicKey, privateKey } = generateKeyPairSync('rsa', { modulusLength: 2048 })
  const jwk = { ...publicKey.export({ format: 'jwk' }), kid: 'test', use: 'sig', alg: 'RS256' }
  const codes = new Map<string, { nonce: string; challenge: string; name: string }>()
  const server = createServer(async (req, res) => {
    const { pathname, searchParams: params } = new URL(req.url!, issuer)
    const json = (value: object, status = 200) => {
      res.writeHead(status, { 'Content-Type': 'application/json', 'Cache-Control': 'no-store' })
      res.end(JSON.stringify(value))
    }
    if (pathname === '/.well-known/openid-configuration') {
      return json({
        issuer,
        authorization_endpoint: issuer + 'authorize',
        token_endpoint: issuer + 'token',
        jwks_uri: issuer + 'jwks',
        response_types_supported: ['code'],
        subject_types_supported: ['public'],
        id_token_signing_alg_values_supported: ['RS256'],
        code_challenge_methods_supported: ['S256'],
        token_endpoint_auth_methods_supported: ['client_secret_basic'],
        scopes_supported: ['openid', 'profile', 'email'],
      })
    }
    if (pathname === '/jwks') return json({ keys: [jwk] })
    if (pathname === '/authorize') {
      const nonce = params.get('nonce')
      const state = params.get('state')
      const challenge = params.get('code_challenge')
      if (
        !nonce ||
        !state ||
        !challenge ||
        params.get('code_challenge_method') !== 'S256' ||
        params.get('response_type') !== 'code' ||
        params.get('redirect_uri') !== callback ||
        params.get('client_id') !== 'test'
      )
        return json({ error: 'invalid_request' }, 400)
      const url = new URL(callback)
      url.searchParams.set('state', fixture.failure === 'state' ? randomUUID() : state)
      if (fixture.failure === 'denied') {
        url.searchParams.set('error', 'access_denied')
      } else {
        const code = randomUUID()
        codes.set(code, {
          nonce: fixture.failure === 'nonce' ? randomUUID() : nonce,
          challenge,
          name: fixture.username,
        })
        url.searchParams.set('code', code)
      }
      res.writeHead(302, { Location: url.href }).end()
      return
    }
    if (pathname === '/token' && req.method === 'POST') {
      fixture.exchanges++
      let data = ''
      for await (const chunk of req) data += chunk
      const body = new URLSearchParams(data)
      const code = body.get('code') ?? ''
      const grant = codes.get(code)
      codes.delete(code)
      const verifier = body.get('code_verifier')
      if (
        !grant ||
        !verifier ||
        req.headers.authorization !== 'Basic ' + Buffer.from('test:' + secret).toString('base64') ||
        body.get('grant_type') !== 'authorization_code' ||
        body.get('redirect_uri') !== callback ||
        grant.challenge !== createHash('sha256').update(verifier).digest('base64url')
      )
        return json({ error: 'invalid_grant' }, 400)
      const now = Math.floor(Date.now() / 1000)
      const claims = {
        iss: issuer,
        aud: 'test',
        iat: now,
        exp: now + 300,
        nonce: grant.nonce,
        sub: 'subject-' + grant.name,
        name: grant.name,
        preferred_username: grant.name.toLowerCase(),
        // Two different subjects can claim the same unverified address.
        email: 'shared@example.invalid',
        email_verified: false,
      }
      const unsigned = encoded({ alg: 'RS256', kid: 'test' }) + '.' + encoded(claims)
      const signature = sign('RSA-SHA256', Buffer.from(unsigned), privateKey).toString('base64url')
      return json({
        token_type: 'Bearer',
        access_token: 'test-access-token',
        id_token: unsigned + '.' + signature,
      })
    }
    json({ error: 'not_found' }, 404)
  })
  const issuer = 'http://127.0.0.1:' + (await listen(server)) + '/'
  // The studio callback must be known before starting Lumi.
  const reservation = createServer()
  const port = await listen(reservation)
  reservation.close()
  const base = studio ?? 'http://127.0.0.1:' + port
  const callback = base + '/auth/callback'
  const fixture = {
    base,
    port,
    env: {
      LUMI_PUBLIC_URL: base,
      LUMI_OIDC_ISSUER: issuer,
      LUMI_OIDC_CLIENT_ID: 'test',
      LUMI_OIDC_CLIENT_SECRET_FILE: secretFile,
    },
    username: 'Alice',
    failure: null as null | 'nonce' | 'state' | 'denied',
    exchanges: 0,
    close() {
      server.close()
      server.closeAllConnections()
    },
  }
  return fixture
}
