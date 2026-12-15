import { Hono } from "hono";
import { z } from "zod";
const app = new Hono();
const User = z.object({ name: z.string().min(1), age: z.number().int().min(0), tags: z.array(z.string()).max(5), email: z.string().email() });
for (let i=0;i<20;i++) app.get(`/r${i}/:id`, c => c.json({ route: i, id: c.req.param("id") }));
app.post("/users", async c => { const r = User.safeParse(await c.req.json()); return r.success ? c.json(r.data, 201) : c.json({ err: r.error.issues.length }, 400); });
const N = +(globalThis.process?.env?.N ?? 2000);
export async function work(){ let h=0; for (let i=0;i<N;i++){ const res = (i%3===0) ? await app.fetch(new Request("http://x/users",{method:"POST",body:JSON.stringify({name:"a"+i,age:i,tags:["x"],email:i%2?"a@b.co":"bad"})})) : await app.fetch(new Request(`http://x/r${i%20}/${i}`)); h=(h+res.status+(await res.text()).length)|0; } return h; }
