// Draws the characters of agents with the code of the original (ClipLab v0.2.0,
// MIT, see its PROVENANCE.md), one SVG for each pose, view and class of sizes.
// Usage: bun run draw.ts <checkout of paperclip> <empty folder>
// Then: python3 pack.py <that folder> <file to write>
import { mkdirSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";

const [paperclip, out] = process.argv.slice(2).map((path) => resolve(path));
const from = (name: string) => import(`${paperclip}/packages/shared/src/${name}.ts`);
const { CHARACTER_STATES, appearanceForPalette } = await from("agent-appearance");
const { CAP_V1_COLORS } = await from("cliplab/palette-tokens");
const { characterDefinition, characterStill } = await from("cliplab/definition");
const { CharacterRenderer } = await from("cliplab/renderer");
const { snapshotSvg } = await from("cliplab/svg-snapshot");

// The smallest size of each class: others in it are drawn alike.
const SIZES = [16, 20, 24, 32, 40, 64, 256];
const FRONT = { rotation: { x: 0, y: 0, z: 0 } };
const PORTRAIT = { rotation: { x: -12, y: -20, z: -4 }, zoom: 1.12 };

function draw(palette: string, pose: string, view: string, size: number): string {
  const isMuted = palette === "muted-dream";
  const definition = characterDefinition(appearanceForPalette(isMuted ? "deep-tide" : palette), isMuted);
  const renderer = new CharacterRenderer(null, { width: 512, height: 512, displaySize: size });
  try {
    const character = {
      ...definition.character, trueFront: view === "front", lockPosition: true,
      followCursor: false, followRotation: false,
    };
    const options = view === "portrait" ? PORTRAIT : FRONT;
    renderer.render(character, characterStill(definition, pose), options);
    return snapshotSvg(renderer.snapshotScene(), "agent-");
  } finally {
    renderer.dispose();
  }
}

mkdirSync(out, { recursive: true });
for (const pose of CHARACTER_STATES)
  for (const view of ["front", "portrait"])
    for (const size of SIZES)
      writeFileSync(`${out}/${pose}.${view}.${size}.svg`, draw("deep-tide", pose, view, size));
// Palettes differ in their colors alone: two of the body, two of its light.
const colors: Record<string, string[]> = {};
for (const palette of Object.keys(CAP_V1_COLORS)) {
  const stops = draw(palette, "rest", "front", 512).matchAll(/stop-color="(#[0-9a-f]{6})"/g);
  colors[palette] = [...stops].map((stop) => stop[1]);
}
writeFileSync(`${out}/colors.json`, JSON.stringify(colors, null, 1));
