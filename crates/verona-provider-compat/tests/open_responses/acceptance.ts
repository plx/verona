// Upstream tests servers. Route each stateless HTTP case through the Rust
// client, then present its decoded result to the original validators (#221).
import assert from "node:assert/strict";
import { join } from "node:path";
import { createInterface } from "node:readline";

const src = join(process.argv[2], "src");
const { testTemplates, runAllTests } = await import(
  join(src, "lib/compliance-tests.ts")
);
const { responseFixture } = await import(
  join(src, "lib/compliance-test-fixtures.ts")
);
const { createResponseBodySchema } = await import(
  join(src, "generated/kubb/zod/createResponseBodySchema.ts")
);

function response(answer) {
  const output = answer.name
    ? {
        type: "function_call",
        id: "fc_1",
        status: "completed",
        call_id: answer.call_id,
        name: answer.name,
        arguments: JSON.stringify(answer.arguments),
      }
    : {
        type: "message",
        id: "msg_1",
        status: "completed",
        role: "assistant",
        content: [{ type: "output_text", text: answer.text, annotations: [] }],
      };
  return { ...responseFixture, output: [output] };
}

function stream(resource) {
  const start = {
    ...resource,
    status: "in_progress",
    completed_at: null,
    output: [],
  };
  const frames = [
    { type: "response.created", sequence_number: 0, response: start },
    { type: "response.completed", sequence_number: 1, response: resource },
  ];
  return new Response(
    frames
      .map(
        (event) =>
          "event: " + event.type + "\ndata: " + JSON.stringify(event) + "\n\n",
      )
      .join("") + "data: [DONE]\n\n",
    { headers: { "Content-Type": "text/event-stream" } },
  );
}

function checkWire(expected, actual) {
  // The generated Zod schema uses an empty object for arbitrary tool
  // parameters. Check the original definitions separately below.
  const parsed = createResponseBodySchema.parse(actual);
  assert.deepEqual({ ...parsed, tools: actual.tools }, { ...actual, tools: actual.tools });
  assert.equal(actual.model, expected.model);
  assert.equal(actual.store, false);
  assert.equal(actual.stream, true);
  assert.equal(actual.input.length, expected.input.length);
  for (const [index, original] of expected.input.entries()) {
    const item = actual.input[index];
    assert.equal(item.role, original.role);
    assert.equal(item.phase, original.phase);
    const parts = Array.isArray(item.content)
      ? item.content
      : [{ text: item.content }];
    const content = parts.map((p) => p.text ?? p.image_url);
    assert.deepEqual(
      content,
      typeof original.content === "string"
        ? [original.content]
        : original.content.map((p) => p.text ?? p.image_url),
    );
  }
  assert.deepEqual(
    (actual.tools ?? []).map(({ strict, ...definition }) => definition),
    expected.tools ?? [],
  );
}

const pending = new Map();
const answers = createInterface({ input: process.stdin });
answers.on("line", (line) => {
  const answer = JSON.parse(line);
  const job = pending.get(answer.id);
  assert(job?.sent, "result without a verified HTTP request");
  assert.deepEqual(answer, { id: answer.id, ...job.reply });
  pending.delete(answer.id);
  job.resolve(answer);
});

let count = 0;
const server = Bun.serve({
  hostname: "127.0.0.1",
  port: 0,
  async fetch(req) {
    assert.equal(req.method, "POST");
    assert.equal(req.headers.get("Authorization"), "Bearer fixture");
    const path = new URL(req.url).pathname;
    const request = await req.json();
    if (path === "/responses") {
      const id = ++count;
      const answer = await new Promise((resolve) => {
        pending.set(id, { request, resolve });
        console.log(JSON.stringify({ port: server.port, id, request }));
      });
      const result = response(answer);
      return request.stream ? stream(result) : Response.json(result);
    }
    const id = Number(path.match(/^\/model\/(\d+)\/responses$/)?.[1]);
    const job = pending.get(id);
    assert(job && !job.sent, "unexpected or duplicate client request");
    checkWire(job.request, request);
    job.sent = true;
    const reply = request.tools?.length
      ? {
          call_id: "call_1",
          name: request.tools[0].name,
          arguments: { location: "San Francisco" },
        }
      : { text: "reply " + id };
    job.reply = reply;
    return stream(response(reply));
  },
});

try {
  const config = {
    baseUrl: server.url.origin,
    model: responseFixture.model,
    runtime: "server",
    apiKey: "fixture",
    authHeaderName: "Authorization",
    useBearerPrefix: true,
  };
  const cases = testTemplates.filter(
    (t) =>
      t.transport !== "websocket" &&
      (t.endpoint ?? "/responses") === "/responses",
  );
  assert.equal(
    testTemplates.filter((t) => t.transport === "websocket").length,
    7,
  );
  assert.equal(
    testTemplates.filter((t) => t.endpoint === "/responses/compact").length,
    2,
  );
  assert.equal(cases.length, 8);
  const results = await runAllTests(config, () => {}, cases);
  for (const result of results) {
    console.error(result.id, result.status, ...(result.errors ?? []));
  }
  assert(results.every((r) => r.status === "passed"));
  assert.equal(count, 7);
  assert.equal(pending.size, 0);
} finally {
  server.stop(true);
  answers.close();
  process.stdin.unref();
}
