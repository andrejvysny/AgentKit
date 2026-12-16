// Reading the sign-in state without side effects is itself an SX-6
// question: no reference page read on 2026-12-10 documents a status
// command (`sbx login` has none). The harness reads `sbx diagnose
// --json` and accepts only an unambiguous answer. Anything else refuses
// the run; record the diagnose output in the SX-6 note and adapt this
// file in a reviewed change.

// Whole words only: "logging", "signing", "author" or "accounting" are
// not about sign-in, and must never read as signed in.
const WORDS = new Set([
  "auth",
  "authn",
  "authentication",
  "authenticated",
  "login",
  "account",
  "credential",
  "credentials",
]);

function words(text) {
  return String(text)
    .replace(/([a-z])([A-Z])/g, "$1 $2")
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);
}

export function aboutSignIn(text) {
  const w = words(text);
  return w.some(
    (x, i) =>
      WORDS.has(x) ||
      (["sign", "signed", "log", "logged"].includes(x) && w[i + 1] === "in"),
  );
}

const TOPIC = { test: aboutSignIn };
const YES =
  /^(ok|pass|passed|success|succeeded|true|signed.?in|logged.?in|authenticated|healthy)$/i;
const NO =
  /^(fail|failed|error|false|signed.?out|logged.?out|unauthenticated|not.?signed.?in|missing|expired)$/i;

// { signedIn: true | false | null, evidence }
export function signInState(diagnose) {
  const verdicts = [];
  const visit = (node, path) => {
    if (!node || typeof node !== "object") return;
    const entries = Object.entries(node);
    const about = entries.some(
      ([k, v]) =>
        TOPIC.test(k) ||
        (typeof v === "string" &&
          /^(name|check|id|title)$/i.test(k) &&
          TOPIC.test(v)),
    );
    if (about && !Array.isArray(node)) {
      for (const [k, v] of entries) {
        if (
          !/^(status|result|ok|passed|state|success|signedIn|loggedIn|authenticated)$/i.test(
            k,
          ) &&
          !TOPIC.test(k)
        ) {
          continue;
        }
        const text = String(v);
        if (typeof v === "boolean" || YES.test(text) || NO.test(text)) {
          const yes = v === true || YES.test(text);
          verdicts.push({ path: `${path}.${k}`, value: v, yes });
        }
      }
    }
    for (const [k, v] of entries) visit(v, path ? `${path}.${k}` : k);
  };
  visit(diagnose, "");
  if (verdicts.length === 0) {
    return { signedIn: null, evidence: "no sign-in field in diagnose --json" };
  }
  const values = new Set(verdicts.map((v) => v.yes));
  const evidence = verdicts
    .map((v) => `${v.path}=${JSON.stringify(v.value)}`)
    .join(", ");
  return values.size === 1
    ? { signedIn: [...values][0], evidence }
    : { signedIn: null, evidence: `conflicting: ${evidence}` };
}
