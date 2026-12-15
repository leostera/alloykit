import React from "react";
import { renderToString } from "react-dom/server";
const h = React.createElement;
function Row({i}){ return h("tr",{className:i%2?"odd":"even"}, h("td",null,i), h("td",null,"name "+i), h("td",{style:{color:"red"}}, h("a",{href:"/u/"+i},"link"))); }
function App({n}){ const rows=[]; for(let i=0;i<n;i++) rows.push(h(Row,{key:i,i})); return h("html",null,h("body",null,h("h1",null,"Users"),h("table",null,h("tbody",null,rows)))); }
const N = +(globalThis.process?.env?.N ?? 200);
export function work(){ let x=0; for(let i=0;i<N;i++){ x=(x+renderToString(h(App,{n:100})).length)|0;} return x; }
