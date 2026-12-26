const fs=require("fs");let s=fs.readFileSync("src/__tests__/views/ConferenceViewNoAnswer.spec.ts","utf8").replace(/\r\n/g,"\n");
const at=s.indexOf("  it('the person is in another call by then");
const common=`
  const say=(m:string)=>process.stderr.write("DBG "+m+"\\n");
  const realWait=(ms:number)=>new Promise<string>((r)=>{const t0=Date.now();const spin=()=>Date.now()-t0>ms?r("late"):setImmediate(spin);spin()});
  async function tryPush(where:string){
    Promise.resolve().then(()=>say(where+" microtask"));
    const off=router.beforeEach((to,from)=>{say(where+" beforeEach "+from.fullPath+" -> "+to.fullPath)});
    const off2=router.afterEach((to,_f,failure)=>{say(where+" afterEach "+to.fullPath+" "+failure)});
    const pushed=router.push('/tenant/T/room/B/call').then((f)=>"pushed "+f,(e)=>"threw "+(e?.stack??e));
    say(where+": "+await Promise.race([pushed,realWait(1000)])+" at "+router.currentRoute.value.fullPath);
    off();off2();
  }
  it('dbg a no join, real clocks', async () => { await openCallPage(); await tryPush('a') })
  it('dbg b no join, fake clocks', async () => { await openCallPage(); clocks(); await tryPush('b') })
  it('dbg c failed join, real clocks again', async () => { await failedJoin(); vi.useRealTimers(); await tryPush('c') })
  it('dbg d failed join answered, fake clocks', async () => {
    answers.set('media:produce', unanswered('media:produce')); await openCallPage(); clocks(); await clickJoin(); say("said "+said()); await tryPush('d') })
  it('dbg e failed join held, no fake clocks at all', async () => {
    answers.set('media:produce', unanswered('media:produce')); holdLeave=true; await openCallPage(); await clickJoin(); say("said "+said()); await tryPush('e') })
  it('dbg f joined, fake clocks', async () => { await openCallPage(); clocks(); await clickJoin(); await tryPush('f') })
})
`;
fs.writeFileSync("src/__tests__/views/ConferenceViewNoAnswer.dbg.spec.ts",s.slice(0,at)+common);
