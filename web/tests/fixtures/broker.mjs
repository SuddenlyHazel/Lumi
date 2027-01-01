// Test only. Faults come from authenticated clients on a disposable loopback listener.
import { Aedes } from 'aedes'
import { createServer } from 'node:net'
import { existsSync, readFileSync, writeFileSync } from 'node:fs'

const crashes = '/data/crashes'
const reading = '/data/reading'
if (existsSync(crashes)) {
  const remaining = Number(readFileSync(crashes))
  if (remaining > 0) {
    writeFileSync(crashes, String(remaining - 1))
    process.exit(23)
  }
}
const broker = await Aedes.createBroker({
  authenticate(_client, username, password, done) {
    done(null, username === 'test' && password?.toString() === 'local-fixture')
  },
})
if (existsSync(reading)) {
  await new Promise((done) =>
    broker.publish(
      {
        cmd: 'publish',
        topic: 'reading',
        payload: readFileSync(reading),
        retain: true,
        qos: 0,
      },
      done,
    ),
  )
}
broker.on('publish', (packet, client) => {
  if (!client) return
  if (packet.topic === 'reading' && packet.retain) writeFileSync(reading, packet.payload)
  if (packet.topic === 'fault') {
    writeFileSync(crashes, packet.payload)
    process.kill(process.pid, 'SIGKILL')
  }
})
createServer(broker.handle).listen(1883, '0.0.0.0')
