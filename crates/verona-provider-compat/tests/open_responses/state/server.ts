// Run the pinned server tests and the actual Verona client against the same
// local state machine. Compare the wire trace for each case (#586).
import assert from "node:assert/strict";
import { join } from "node:path";
import { createInterface } from "node:readline";

const src = join(process.argv[2], "src");
const { runAllTests, testTemplates } = await import(join(src, "lib/compliance-tests.ts"));
const { responseFixture } = await import(join(src, "lib/compliance-test-fixtures.ts"));
const schema = async (name) =>
  (await import(join(src, "generated/kubb/zod/" + name + ".ts")))[name];
const create = await schema("webSocketResponseCreateEventSchema");
const compact = await schema("compactResponseMethodPublicBodySchema");

const window = [{
  type: "compaction", id: "cmp_1", encrypted_content: "opaque", created_by: "fixture",
}];
const usage = {
  input_tokens: 24, output_tokens: 3, total_tokens: 27,
  input_tokens_details: { cached_tokens: 0 }, output_tokens_details: { reasoning_tokens: 0 },
};
let connections = 0, nextId = 0;
const log = [];
let active = "";
const server = Bun.serve({
  hostname: "127.0.0.1", port: 0,
  async fetch(req, server) {
    const path = new URL(req.url).pathname;
    assert.equal(req.headers.get("Authorization"), "Bearer fixture");
    if (path === "/responses") {
      const data = { connection: ++connections, previous: null };
      if (server.upgrade(req, { data })) return;
      throw new Error("upgrade expected");
    }
    assert.equal(path, "/responses/compact");
    const request = await req.json();
    log.push({ request });
    if (!request.model) return Response.json({ error: { code: "model_required" } }, { status: 422 });
    compact.parse(request);
    return Response.json({
      object: "response.compaction", id: "compact_1", created_at: 10, output: window, usage,
    });
  },
  websocket: {
    message(ws, text) {
      const request = JSON.parse(text);
      const { previous, connection } = ws.data;
      const record = { request, connection };
      log.push(record);
      ws.data.previous = null;
      const send = (event) => ws.send(JSON.stringify(event));
      const error = (code) => {
        record.error = code;
        send({ type: "error", status: 400, error: { code, message: "fixture error" } });
      };
      if (request.input[0]?.type === "compaction") {
        assert.deepEqual(request.input.slice(0, -1), window);
        assert(!("previous_response_id" in request));
      } else {
        create.parse(request);
      }
      assert.equal(request.type, "response.create");
      if (request.previous_response_id && (request.previous_response_id !== previous ||
          active === "websocket-previous-response-not-found")) {
        return error("previous_response_not_found");
      }
      if (request.input[0]?.type === "function_call_output" ||
          (request.previous_response_id && active === "websocket-failed-continuation-evicts-cache")) {
        return error("invalid_request_error");
      }
      const id = "resp_" + (++nextId);
      record.id = id;
      ws.data.previous = id;
      const resource = { ...responseFixture, id, previous_response_id: request.previous_response_id ?? null };
      send({ type: "response.created", sequence_number: 0, response: {
        ...resource, status: "in_progress", completed_at: null,
      }});
      send({ type: "response.completed", sequence_number: 1, response: {
        ...resource, output: [{ type: "message", id: "msg_" + nextId, role: "assistant",
          status: "completed", content: [{ type: "output_text", text: "OK", annotations: [] }] }],
      }});
    },
  },
});

function plain(input) {
  if (typeof input === "string") return [["user", input]];
  return input.map(({ role, content, type }) => [
    role ?? type, Array.isArray(content) ? content[0].text : content,
  ]);
}

function compare(id, reference, actual) {
  if (id === "compact-missing-model") {
    assert.equal(actual.length, 0); // Rejected before dispatch.
    return;
  }
  for (const { request } of actual) {
    assert.equal(request.model, responseFixture.model);
    if (request.type) assert.equal(request.store, false);
  }
  if (id !== "websocket-previous-response-not-found") {
    assert.deepEqual(plain(actual[0].request.input), plain(reference[0].request.input));
  }
  const [first, second, last] = actual;
  switch (id) {
    case "compact-response":
      assert.equal(first.request.prompt_cache_key, reference[0].request.prompt_cache_key);
      break;
    case "websocket-response":
      assert.equal(actual.length, 1);
      break;
    case "websocket-compact-new-chain":
      assert.deepEqual(plain(second.request.input), plain(reference[1].request.input));
      break;
    case "websocket-sequential-responses":
    case "websocket-continuation":
      assert.equal(first.connection, second.connection);
      assert.deepEqual(plain(second.request.input), plain(reference[1].request.input));
      assert.equal(second.request.previous_response_id,
        id === "websocket-continuation" ? first.id : undefined);
      break;
    case "websocket-reconnect-store-false-recovery":
      assert.notEqual(first.connection, second.connection);
      assert(!second.request.previous_response_id);
      assert.equal(second.request.input.length, 3);
      break;
    case "websocket-previous-response-not-found":
    case "websocket-failed-continuation-evicts-cache":
      assert.equal(first.connection, second.connection);
      assert.equal(second.request.previous_response_id, first.id);
      assert.equal(second.error, id === "websocket-previous-response-not-found" ?
        "previous_response_not_found" : "invalid_request_error");
      assert.notEqual(last.connection, first.connection);
      assert(!last.request.previous_response_id);
      assert.equal(last.request.input.length, 3);
      break;
    default: throw new Error(id);
  }
}

const config = {
  baseUrl: server.url.origin, model: responseFixture.model, runtime: "server",
  apiKey: "fixture", authHeaderName: "Authorization", useBearerPrefix: true,
};
const cases = testTemplates.filter((t) =>
  t.transport === "websocket" || t.endpoint === "/responses/compact");
const input = createInterface({ input: process.stdin });
const answers = input[Symbol.asyncIterator]();
try {
  assert.equal(cases.length, 9);
  for (const test of cases) {
    active = "";
    const [result] = await runAllTests(config, () => {}, [test]);
    assert.equal(result.status, "passed", test.id + " " + JSON.stringify(result.errors));
    const reference = log.splice(0);
    active = test.id;
    console.log(JSON.stringify({
      id: test.id, port: server.port, model: config.model, requests: reference.map(x => x.request),
    }));
    assert.equal((await answers.next()).value, test.id);
    const actual = log.splice(0);
    compare(test.id, reference, actual);
    console.error(test.id, result.status, "Verona requests", actual.length);
  }
} finally {
  server.stop(true);
  input.close();
  process.stdin.unref();
}
