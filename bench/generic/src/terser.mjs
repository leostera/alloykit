import { minify } from "terser";
const N = +(globalThis.process?.env?.N ?? 20);
let code=""; for(let i=0;i<40;i++) code+=`export function f${i}(a,b){ const unused=${i}; if (false) { console.log(a) } return a*${i}+b+(function(){return ${i}*2})(); }\n`;
export async function work(){ let h=0; for(let i=0;i<N;i++){ const r=await minify(code,{module:true}); h=(h+r.code.length)|0;} return h; }
