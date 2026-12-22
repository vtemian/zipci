// Shared by the Node jobs and the browser playground. Treat both inputs as data.
export function catalog(source) {
  let messages;
  try {
    messages = JSON.parse(source);
  } catch {
    throw new Error("Invalid JSON. Check the quotes and commas.");
  }
  if (!messages || typeof messages !== "object" || Array.isArray(messages) || !Object.keys(messages).length) {
    throw new Error("Expected an object with at least one translation.");
  }
  for (const [key, text] of Object.entries(messages)) {
    if (!key.trim()) throw new Error("Give each translation a key.");
    if (typeof text !== "string" || !text.trim()) throw new Error(`“${key}” needs a translation.`);
    if (/[{}]/.test(text.replace(/\{\w+\}/g, ""))) throw new Error(`Check the braces in “${key}”.`);
  }
  return messages;
}

function variables(text) {
  return (text.match(/\{\w+\}/g) || []).sort().join(" ");
}

export function compare(en, es) {
  for (const key of new Set([...Object.keys(en), ...Object.keys(es)])) {
    if (!Object.hasOwn(en, key)) throw new Error(`Add “${key}” to en.json.`);
    if (!Object.hasOwn(es, key)) throw new Error(`Add “${key}” to es.json.`);
    const expected = variables(en[key]);
    if (variables(es[key]) !== expected) {
      throw new Error(`es.json → “${key}” must use ${expected || "no placeholders"}.`);
    }
  }
}
