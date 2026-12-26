const fs=require("fs");let s=fs.readFileSync("src/__tests__/views/ConferenceViewNoAnswer.spec.ts","utf8").replace(/\r\n/g,"\n");
const at=s.indexOf("it('the person is in another call by then");let head=s.slice(0,at),cell=s.slice(at);
cell=cell.replace(/await pass\(6_000\)/,`{ const real=globalThis.setTimeout; const seen=new Map(); (globalThis as any).setTimeout=(f:any,ms:any,...a:any[])=>{const k=String(ms)+" "+(new Error().stack??"").split("\\n").slice(2,6).join("|").slice(0,400);seen.set(k,(seen.get(k)??0)+1);return (real as any)(f,ms,...a)}; for(let i=0;i<20;i++){await pass(20)}; process.stderr.write("SEEN "+JSON.stringify([...seen].sort((a:any,b:any)=>b[1]-a[1]).slice(0,8),null,1)+" timers="+vi.getTimerCount()+"\\n"); (globalThis as any).setTimeout=real }`);
let n=0;cell=cell.replace(/\n    (?=await |expect)/g,()=>`\n    process.stderr.write("STEP ${++n}\\n")\n    `);
fs.writeFileSync("src/__tests__/views/ConferenceViewNoAnswer.dbg.spec.ts",head+cell);
