import fs from 'fs'; import path from 'path';
const dir = process.argv[2], target = process.argv[3];
let best=null;
for (const f of fs.readdirSync(dir)) { const j=JSON.parse(fs.readFileSync(path.join(dir,f))); for (const s of j.result) if (s.url.endsWith(target)) best=s; }
const src = fs.readFileSync(target.startsWith('/')?target:path.resolve(target),'utf8');
const cnt = new Uint8Array(src.length).fill(1);
// apply function ranges in order: each range sets count; nested later ranges override
const ranges=[]; for (const fn of best.functions) for (const r of fn.ranges) ranges.push(r);
ranges.sort((a,b)=> a.startOffset-b.startOffset || (b.endOffset-b.startOffset)-(a.endOffset-a.startOffset));
// process by increasing nesting: sort by length desc
ranges.sort((a,b)=>(b.endOffset-b.startOffset)-(a.endOffset-a.startOffset));
for (const r of ranges) cnt.fill(r.count>0?1:0, r.startOffset, Math.min(r.endOffset,src.length));
let ex=0; for (const c of cnt) ex+=c;
console.log(JSON.stringify({bytes:src.length, executedBytes:ex, executedPct:+(100*ex/src.length).toFixed(1)}));
