// Tests of the module's JavaScript API that the book's examples don't
// cover: inputs read with promises, setInputs, errors, and limits.
//
//   node crates/superdb-wasm/tests/api.mjs PKG
//
// PKG is wasm-bindgen's output directory (--target web).  Each test gets
// a fresh instance of the module.  It exits nonzero if any test fails.

import { readFileSync } from "node:fs"
import { resolve } from "node:path"
import { pathToFileURL } from "node:url"

const [pkg] = process.argv.slice(2)
if (!pkg) {
  console.error("usage: node api.mjs PKG")
  process.exit(2)
}
const glue = pathToFileURL(resolve(pkg, "superdb_wasm.js")).href
const bytes = readFileSync(resolve(pkg, "superdb_wasm_bg.wasm"))
let instances = 0

async function fresh() {
  const mod = await import(`${glue}?${instances++}`)
  const exports = await mod.default({ module_or_path: bytes })
  return { mod, memory: exports.memory }
}

// Settles p, failing if it takes longer than ms (a run that never settles).
function within(p, ms = 20000) {
  let timer
  return Promise.race([
    p.finally(() => clearTimeout(timer)),
    new Promise((_, reject) => {
      timer = setTimeout(() => reject(new Error(`still pending after ${ms} ms`)), ms)
    }),
  ])
}

async function rejection(p) {
  try {
    const v = await within(p)
    return { value: v }
  } catch (e) {
    return { error: e }
  }
}

function file(name, text, { async = false, delay = 0 } = {}) {
  const b = new TextEncoder().encode(text)
  return {
    name,
    size: b.length,
    read: (off, len) => {
      const s = b.slice(off, off + len)
      if (!async) return s
      return new Promise((res) => setTimeout(() => res(s), delay))
    },
  }
}

const tests = {
  // An input read with promises that can't fit in memory fails the run
  // with an error, rather than trapping in the future that reads it and
  // leaving the promise pending.
  async "an async input too big for memory is an error"() {
    const { mod } = await fresh()
    for (const size of [3.9e9, 5e9]) {
      const read = async (_off, len) => new Uint8Array(Math.min(len, 1 << 20))
      const r = await rejection(mod.run({ program: "count()", outputFormat: "sup", inputs: [{ name: "f.json", size, read }] }))
      if (!r.error || !/file too large to read into memory/.test(r.error.message)) {
        throw new Error(`size ${size}: ${r.error ? r.error.message : "no error"}`)
      }
    }
    // And the module still works.
    expect(await within(mod.run({ program: "values 1+1", input: "", outputFormat: "sup" })), "2\n")
  },

  // Recursion and nesting deeper than the browser's stack would allow give
  // error values or errors, as native super's limits do, and don't leak.
  async "deep recursion and nesting don't overflow the stack"() {
    const { mod, memory } = await fresh()
    const udf = { program: 'fn overflow(n): (overflow(n+1)) values overflow(this)', input: "1", outputFormat: "sup" }
    expect(await within(mod.run(udf)), 'error("stack overflow in function \\"overflow\\"")\n')
    const deep = "[".repeat(5000) + "1" + "]".repeat(5000)
    const before = memory.buffer.byteLength
    for (let i = 0; i < 50; i++) {
      await within(mod.run(udf))
      const r = await rejection(mod.run({ program: "count()", input: deep, outputFormat: "sup" }))
      if (!r.error || r.error instanceof RangeError) throw new Error(`nesting 5000: ${r.error ?? r.value}`)
      const q = await rejection(mod.run({ program: "values " + deep, input: "", outputFormat: "sup" }))
      if (!q.error || q.error instanceof RangeError || !/nested too deeply/.test(q.error.message)) {
        throw new Error(`query nested 5000: ${q.error ?? q.value}`)
      }
    }
    const grew = (memory.buffer.byteLength - before) / 1048576
    if (grew > 32) throw new Error(`memory grew ${grew} MB over 50 runs`)
  },

  // A useLoaded run's own input isn't added to setInputs's inputs.
  async "a useLoaded run's input doesn't stay"() {
    const { mod } = await fresh()
    mod.setInputs([file("f.sup", "{a:1}\n{a:2}\n", { async: true })])
    expect(await within(mod.run({ useLoaded: true, input: "{a:3}", program: "count()", outputFormat: "sup" })), "3\n")
    expect(await within(mod.run({ useLoaded: true, program: "count()", outputFormat: "sup" })), "2\n")
  },

  // A run still reading its inputs doesn't undo a later setInputs.
  async "a pending run doesn't overwrite a newer setInputs"() {
    const { mod } = await fresh()
    mod.setInputs([file("a.sup", "{a:1}\n", { async: true, delay: 50 })])
    const pending = mod.run({ useLoaded: true, program: "values a", outputFormat: "sup" })
    await new Promise((r) => setTimeout(r, 10))
    mod.setInputs([file("b.sup", "{b:2}\n")])
    expect(await within(pending), "1\n")
    expect(await within(mod.run({ useLoaded: true, program: "values b", outputFormat: "sup" })), "2\n")
  },

  // Data read with promises is read once and kept for later runs.
  async "an async input is read once"() {
    const { mod } = await fresh()
    const f = file("f.sup", "{a:1}\n{a:2}\n", { async: true })
    let calls = 0
    const read = f.read
    f.read = (o, l) => (calls++, read(o, l))
    mod.setInputs([f])
    expect(await within(mod.run({ useLoaded: true, program: "count()", outputFormat: "sup" })), "2\n")
    const after = calls
    expect(await within(mod.run({ useLoaded: true, program: "sum(a)", outputFormat: "sup" })), "3\n")
    if (calls !== after) throw new Error(`read ${calls - after} more times`)
  },

  // A query naming a file that isn't an input fails to compile with "file
  // does not exist", as native super's does (const-from-err.yaml).
  async "a missing file is a compile error"() {
    const { mod } = await fresh()
    const r = await rejection(
      mod.run({ program: "const x = [values {x:1},2 | put y[(from noa.json | bar+1)]:=1]\nvalues x", outputFormat: "sup" }),
    )
    const msg = r.error?.message ?? ""
    for (const want of ["file does not exist", "cannot read data in constant expression", 'no such field "bar"']) {
      if (!msg.includes(want)) throw new Error(`no ${JSON.stringify(want)} in: ${msg || r.value}`)
    }
  },
}

function expect(got, want) {
  if (got !== want) throw new Error(`got ${JSON.stringify(got)}, want ${JSON.stringify(want)}`)
}

// A trap in the module's own microtasks escapes as an uncaught error (and
// leaves a run pending, which within reports): note it and go on.
let uncaught = []
process.on("uncaughtException", (e) => uncaught.push(e.message))
process.on("unhandledRejection", (e) => uncaught.push(e?.message ?? String(e)))

let failed = 0
for (const [name, t] of Object.entries(tests)) {
  uncaught = []
  try {
    await t()
    if (uncaught.length) throw new Error(`uncaught: ${uncaught.join("; ")}`)
    console.log(`ok   ${name}`)
  } catch (e) {
    failed++
    console.log(`FAIL ${name}: ${e.message}`)
  }
}
console.log(`${Object.keys(tests).length - failed} passed, ${failed} failed`)
process.exit(failed ? 1 : 0)
