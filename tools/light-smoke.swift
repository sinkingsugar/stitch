// Local smoke test for the disposable dashboard sidecar. Never prints content.
import CryptoKit
import Foundation

struct Grant: Decodable { let key: Data; let node: String; let expires: Int; let url: URL }
struct Pull: Encodable { let id: String; let at: Int }
struct Reply: Decodable {
  struct Card: Decodable { let lane, title, subtitle: String; let at: Int }
  let id, node: String
  let at: Int
  let cards: [Card]
}
func now() -> Int { Int(Date().timeIntervalSince1970) }
enum Failure: Error { case invalid }
func smoke() async throws {
  let worker = CommandLine.arguments.count == 3 && CommandLine.arguments.last == "--worker"
  guard worker || CommandLine.arguments.count == 2 else { throw Failure.invalid }
  let grant = try JSONDecoder().decode(Grant.self, from: Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1])))
  guard grant.expires > now(), grant.key.count == 32 else { throw Failure.invalid }
  let key = SymmetricKey(data: grant.key)
  let pull = Pull(id: UUID().uuidString, at: now())
  let url = worker ? grant.url : URL(string: "http://127.0.0.1:39761/v1/dashboard")!
  guard url.scheme == "http", url.host == "127.0.0.1" else { throw Failure.invalid }
  var req = URLRequest(url: url, timeoutInterval: 8)
  req.httpMethod = "POST"
  req.setValue("application/octet-stream", forHTTPHeaderField: "Content-Type")
  req.httpBody = try AES.GCM.seal(JSONEncoder().encode(pull), using: key, authenticating: Data("stitch.light.v1.request".utf8)).combined
  let session = URLSession(configuration: .ephemeral)
  let (body, response) = try await session.data(for: req)
  guard (response as? HTTPURLResponse)?.statusCode == 200 else { throw Failure.invalid }
  let data = try AES.GCM.open(AES.GCM.SealedBox(combined: body), using: key, authenticating: Data("stitch.light.v1.response".utf8))
  let reply = try JSONDecoder().decode(Reply.self, from: data)
  guard reply.id == pull.id, reply.node == grant.node, (now()-90...now()+90).contains(reply.at), reply.cards.count <= 42 else { throw Failure.invalid }
  let (again, status) = try await session.data(for: req)
  guard (status as? HTTPURLResponse)?.statusCode == 400, again.isEmpty else { throw Failure.invalid }
}
do {
  try await smoke()
  print("Encrypted dashboard round trip and replay rejection passed")
} catch {
  print("Light dashboard smoke failed")
  exit(1)
}
