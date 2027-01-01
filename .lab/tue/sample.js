// sample.js: what the rows say, once a second, in one mongosh that stays.
const d = db.getSiblingDB('roomler'), at = (x) => (x ? x.getTime() : null)
while (true) {
  const t = Date.now()
  try {
    const agents = d.agents.find({}, { name: 1, status: 1, last_seen_at: 1 }).toArray().map((a) => [a.name, String(a.status), at(a.last_seen_at)])
    const nodes = d.overlay_nodes.find({}, { name: 1, status: 1, overlay_ip: 1, deleted_at: 1 }).toArray().map((n) => [n._id.toHexString(), n.name, n.overlay_ip, String(n.status), at(n.deleted_at)])
    print(JSON.stringify({ t, took: Date.now() - t, agents, nodes }))
  } catch (e) { print(JSON.stringify({ t, took: Date.now() - t, err: String(e.message).slice(0, 80) })) }
  sleep(1000)
}
