import * as prettier from "prettier/standalone";
import * as ts from "prettier/plugins/typescript";
import * as estree from "prettier/plugins/estree";
const N = +(globalThis.process?.env?.N ?? 10);
let code=""; for(let i=0;i<60;i++) code+=`export const f${i} = (a: number, b: string): string => { if (a>${i}) { return b+ ${i} } else { return [1,2,3].map(x=>x*a).join(",") } }\n`;
export async function work(){ let h=0; for(let i=0;i<N;i++){ const r=await prettier.format(code,{parser:"typescript",plugins:[ts,estree]}); h=(h+r.length)|0;} return h; }
