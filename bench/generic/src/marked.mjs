import { marked } from "marked";
const N = +(globalThis.process?.env?.N ?? 200);
let doc = ""; for (let i=0;i<60;i++) doc += `## Section ${i}\n\nSome *emph* and **bold** with [link](http://x/${i}) and \`code\`.\n\n- a\n- b ${i}\n\n\`\`\`js\nconst x=${i};\n\`\`\`\n\n> quote <b>${i}</b>\n\n`;
export function work(){ let h=0; for (let i=0;i<N;i++){ const s=marked.parse(doc); h=(h+s.length)|0; } return h; }
