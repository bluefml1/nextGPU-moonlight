import { spawnSync } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const decoder = join(root, "web", "libopenh264", "decoder.js");

function present() {
    if (!existsSync(decoder)) {
        return false;
    }
    return statSync(decoder).size > 1000;
}

if (present()) {
    process.exit(0);
}

const script = join(root, "scripts", "build-openh264-decoder.sh");
const result = spawnSync("sh", [script], { stdio: "inherit", cwd: root });
if (result.status !== 0 || !present()) {
    console.error("");
    console.error("web/libopenh264/decoder.js is missing.");
    console.error("Build it with scripts/build-openh264-decoder.sh (Docker), then re-run npm run build.");
    console.error("The release package serves that file at /libopenh264/decoder.js.");
    process.exit(result.status || 1);
}
