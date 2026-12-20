
// The module's API, over the glue above.  When a call ends the module, a
// WebAssembly trap (a RuntimeError: a panic, or running out of memory) or
// the browser's own stack overflow (a RangeError, or in Firefox an
// InternalError), what the module held is never released, so it can't be
// used again.  These functions then make a new instance of the compiled
// module, which has memory of its own, give it the inputs setInputs last
// gave, and fail the call with an ordinary Error that says what happened,
// so later calls work.  Each instance has a glue of its own (makeGlue), so
// a callback of the old one's that runs later can't reach the new one.

let current = engine(makeGlue())
// What was compiled, for new instances.
let compiled
// The argument setInputs last succeeded with, if it has.
let loaded

function engine(glue) {
  let kill
  const died = new Promise((_, reject) => (kill = reject))
  died.catch(() => {})
  return { glue, died, kill }
}

/**
 * Loads the module (see wasm-bindgen's `init`).
 */
export default async function init(module_or_path) {
  const exports = await current.glue.init(module_or_path)
  compiled = current.glue.module()
  return exports
}

/**
 * Loads the module synchronously (see wasm-bindgen's `initSync`).
 */
export function initSync(module) {
  const exports = current.glue.initSync(module)
  compiled = current.glue.module()
  return exports
}

export function parse(program) {
  return call((g) => g.parse(program))
}

export function version() {
  return call((g) => g.version())
}

export function start() {
  call((g) => g.start())
}

export function setInputs(inputs) {
  const n = call((g) => g.setInputs(inputs))
  loaded = { inputs }
  return n
}

export function run(opts) {
  const e = current
  let p
  try {
    p = e.glue.run(opts)
  } catch (err) {
    return Promise.reject(crashed(e, err))
  }
  // A run that was under way when another ended the module fails too.
  return Promise.race([p, e.died]).catch((err) => {
    throw crashed(e, err)
  })
}

function call(f) {
  const e = current
  try {
    return f(e.glue)
  } catch (err) {
    throw crashed(e, err)
  }
}

function isBroken(err) {
  return (
    err instanceof WebAssembly.RuntimeError ||
    err instanceof RangeError ||
    (err instanceof Error && err.name === "InternalError")
  )
}

// crashed restarts the module if err ended it, and returns the error to
// report.
function crashed(e, err) {
  if (!isBroken(err)) return err
  let why
  if (!(err instanceof WebAssembly.RuntimeError)) {
    why = "query or data nested too deeply for the browser"
  } else {
    // A trap when allocating fails: WebAssembly gives a module at most 4 GB.
    const memory = e.glue.exports()?.memory
    const mb = memory ? Math.round(memory.buffer.byteLength / 1048576) : 0
    why = mb >= 3584 ? `out of memory (the engine had ${mb} MB)` : `the query engine crashed (${err.message})`
  }
  restart(e)
  return new Error(`${why}; it has restarted, so other queries can run`, { cause: err })
}

function restart(e) {
  if (current !== e || compiled === undefined) return
  e.kill(new Error("the query engine restarted while this query ran; run it again"))
  const glue = makeGlue()
  glue.initSync({ module: compiled })
  current = engine(glue)
  if (loaded) {
    try {
      glue.setInputs(loaded.inputs)
    } catch {
      loaded = undefined
    }
  }
}
