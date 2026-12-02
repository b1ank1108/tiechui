(send, log, storeOps) => {
  const parseJson = JSON.parse;
  const stringifyJson = JSON.stringify;
  const JsError = Error;
  const JsTypeError = TypeError;
  const pending = new Map();
  const assertKey = key => {
    if (typeof key !== "string") {
      throw new JsTypeError("Store key must be a string");
    }
  };
  return {
    tools: new Proxy(Object.create(null), {
      get(_, name) {
        if (typeof name !== "string" || name === "then") return undefined;
        return (args = {}) => new Promise((resolve, reject) => {
          let serialized, error = "";
          try {
            serialized = stringifyJson(args);
            if (serialized === undefined) throw new JsError("Tool arguments must be JSON");
          } catch (e) { error = String(e); }
          const index = send(name, serialized ?? "null", error);
          pending.set(index, { resolve, reject, error: new JsError() });
        });
      }
    }),
    console: { log: (...args) => log(args.map(value =>
      typeof value === "string" ? value : stringifyJson(value) ?? String(value)
    ).join(" ")) },
    store(key, value) {
      assertKey(key);
      let serialized;
      try {
        serialized = stringifyJson(value);
      } catch (e) {
        throw new JsError(`Store value must be JSON-serializable: ${e && e.message ? e.message : e}`);
      }
      if (serialized === undefined) {
        throw new JsError("Store value must be JSON-serializable");
      }
      storeOps.set(key, serialized);
    },
    load(key) {
      assertKey(key);
      const raw = storeOps.get(key);
      return raw === undefined ? undefined : parseJson(raw);
    },
    storeKeys() {
      return storeOps.keys();
    },
    storeDelete(key) {
      assertKey(key);
      return storeOps.del(key);
    },
    deliver(index, name, payload, failed, structured) {
      const entry = pending.get(index);
      if (!entry) return;
      pending.delete(index);
      if (failed) {
        entry.error.message = payload;
        entry.error.tool = name;
        entry.reject(entry.error);
        return;
      }
      if (!structured) {
        entry.resolve(payload);
        return;
      }
      let value;
      try {
        value = parseJson(payload);
      } catch (e) {
        entry.error.message = `Failed to decode structured result from ${name}: ${e && e.message ? e.message : e}`;
        entry.error.tool = name;
        entry.reject(entry.error);
        return;
      }
      entry.resolve(value);
    },
    serialize: value => value === undefined ? undefined :
      typeof value === "string" ? value : stringifyJson(value, null, 2)
  };
}
