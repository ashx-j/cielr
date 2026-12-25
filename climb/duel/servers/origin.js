// The server behind the proxies of the duel, and one of its own right. `node origin.js <port> [cert key]`
const http = require('http')
const https = require('https')
const fs = require('fs')
const crypto = require('crypto')

const [port, cert, key] = process.argv.slice(2)
const words = (text, size) => text.repeat(Math.ceil(size / text.length)).slice(0, size)

function answer(req, res) {
  const url = new URL(req.url, 'http://x')
  const number = (name, or) => Number(url.searchParams.get(name) ?? or)
  const json = (status, value, headers = {}) => {
    const text = JSON.stringify(value)
    res.writeHead(status, { 'content-type': 'application/json', 'content-length': text.length, ...headers })
    res.end(text)
  }
  const whole = (done) => {
    const hash = crypto.createHash('sha256')
    let length = 0
    req.on('data', (piece) => { hash.update(piece); length += piece.length })
    req.on('end', () => done({ length, sha: hash.digest('hex').slice(0, 16) }))
  }
  switch (url.pathname) {
    case '/echo':
      return whole((body) => json(200, body))
    case '/lines':
      return whole(() => json(200, { method: req.method, headers: req.rawHeaders }))
    // Refuses before it read the body.
    case '/early':
      return json(number('status', 429), { error: { message: 'refused early', filler: words('refusal ', number('size', 100)) } },
        url.searchParams.has('close') ? { connection: 'close' } : {})
    // Starts a good answer at once and ends it once it has the body.
    case '/duplex':
      res.writeHead(200, { 'content-type': 'text/event-stream' })
      res.write('data: started\n\n')
      return whole((body) => res.end(`data: ${JSON.stringify(body)}\n\n`))
    case '/sse': {
      req.resume()
      res.writeHead(200, { 'content-type': 'text/event-stream', 'cache-control': 'no-cache' })
      const pauses = (url.searchParams.get('pauses') ?? '0').split(',').map(Number)
      const next = (at) => {
        if (at === pauses.length) return res.end('data: [DONE]\n\n')
        setTimeout(() => { res.write(`event: tick\ndata: ${at} ${words('x', number('size', 20))}\n\n`); next(at + 1) }, pauses[at] * 1000)
      }
      return next(0)
    }
    case '/trailers':
      res.writeHead(200, { trailer: 'x-check, x-more' })
      if (req.method === 'HEAD') return res.end()
      res.write('some words')
      res.addTrailers({ 'x-check': 'abc', 'x-more': words('y', number('size', 10)) })
      return res.end()
    case '/interim':
      if (req.httpVersion !== '1.0') res.writeProcessing()
      res.writeEarlyHints({ link: '</style.css>; rel=preload' })
      res.writeContinue()
      return whole((body) => json(200, body))
    case '/until-close':
      res.useChunkedEncodingByDefault = false
      res.shouldKeepAlive = false
      res.removeHeader('transfer-encoding')
      res.writeHead(200, { connection: 'close' })
      return whole(() => res.end(words('until close ', number('size', 100000))))
    case '/headers':
      for (let at = 0; at < number('count', 10); at++) res.setHeader(`x-filler-${at}`, words('h', number('size', 100)))
      res.setHeader('set-cookie', ['a=1; path=/', 'b=2; path=/', 'c=3'])
      return whole((body) => json(200, body))
    case '/status':
      res.writeHead(number('code', 204), number('code', 204) === 304 ? { etag: '"x"' } : {})
      return whole(() => res.end())
    case '/bytes':
      return whole(() => {
        res.writeHead(200, { 'content-length': number('size', 1000) })
        res.end(words('0123456789abcdef', number('size', 1000)))
      })
    case '/break':
      res.writeHead(200, url.searchParams.has('chunked') ? {} : { 'content-length': 100000 })
      return res.write(words('broken ', 50000), () => setTimeout(() => res.socket.destroy(), 50))
    case '/slow':
      return whole((body) => setTimeout(() => json(200, body), number('ms', 1000)))
    default:
      return json(404, { path: url.pathname })
  }
}

const options = cert ? { cert: fs.readFileSync(cert), key: fs.readFileSync(key) } : {}
const server = (cert ? https : http).createServer(options, answer)
process.on('uncaughtException', (error) => console.error(error.stack))
server.requestTimeout = 0
server.keepAliveTimeout = Number(process.env.KEEP ?? 5000)
server.on('checkContinue', answer)
server.listen(Number(port), '::')
