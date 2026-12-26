// mutate.cjs <id> : applies one mutation to the checkout it stands in; `list <kind>` prints the ids of a kind.
const fs=require('fs');
const C='crates/modules/conference/src/',U='ui/src/';
const M={
 unit_abort:['unit',C+'media/answer.rs',[
   [/        tokio::spawn\(async move \{/,'        let task = tokio::spawn(async move {'],
   [/(\s+)\/\/ Out of time, or the task ended without an answer\.\n\s+Ok\(Err\(_\)\) \| Err\(_\) => Err\(self\.given_up\(\)\),/,'\n            Ok(Err(_)) | Err(_) => {\n                task.abort();\n                Err(self.given_up())\n            }']]],
 unit_turn:['unit',C+'media/answer.rs',[
   [/timeout_at\(self\.asked \+ self\.answers\.within, ops\.lock\(\)\)\n\s+\.await\n\s+\.map_err\(\|_\| self\.given_up\(\)\)/,'Ok(ops.lock().await)']]],
 unit_unsettled:['unit',C+'media/room_manager.rs',[[/p\.unsettled\.extend\(asked\);/,'let _ = &asked;']]],
 unit_pair:['unit',C+'media/room_manager.rs',[[/let send = on\.create_webrtc_transport\(send_options\)\.await\?;/,'let send = on.create_webrtc_transport(send_options).await?;\n                std::mem::forget(send.clone());']]],
 wire_unnamed:['wire',C+'ws_media.rs',[[/"message": NotAnswered\.to_string\(\), "request": msg_type/,'"message": NotAnswered.to_string(), "for": msg_type']]],
 wire_join_named:['wire',C+'ws_media.rs',[[/if msg_type != JOIN \{/,'if msg_type != "" {']]],
 wire_deadline:['wire',C+'media_cluster.rs',[[/            \| "media:connect_transport"\n\s+\| "media:produce"\n\s+\| "media:consume"\n\s+\| "media:producer_pause"\n/,'']]],
 wire_pause_untold:['wire',C+'ws_media.rs',[[/send_not_answered\(state, connection_id, "media:producer_pause"\)\.await;/,'send_not_answered(state, connection_id, "media:producer_pause").await;\n            return;']]],
 wire_connect_untold:['wire',C+'ws_media.rs',[[/send_not_answered\(state, connection_id, "media:connect_transport"\)\.await;/,'']]],
 ui_no_redial:['ui',U+'views/conference/ConferenceView.vue',[[/if \(!sessionEnded\(\) && !conferenceStore\.roomId\) wsStore\.forceRedial\(\)/,'']]],
 ui_old_id:['ui',U+'stores/ws.ts',[[/      \/\/ #5302 — the old socket's id goes with it[^\n]*\n[^\n]*\n      connectionId\.value = null\n/,'']]],
 ui_redial_in_a_call:['ui',U+'views/conference/ConferenceView.vue',[[/ && !conferenceStore\.roomId\) wsStore/,') wsStore']]],
 ui_no_bound:['ui',U+'views/conference/ConferenceView.vue',[[/LEAVE_WAIT_MS = 5_000/,'LEAVE_WAIT_MS = 60_000']]],
 ui_unnamed_ends:['ui',U+'stores/conference.ts',[[/ANSWERS_TO\[data\?\.request \?\? ''\] \?\? \[\]/,"ANSWERS_TO[data?.request ?? 'media:produce'] ?? []"]]],
 ui_deaf:['ui',U+'stores/conference.ts',[[/    ws\.onMediaMessage\('media:error', handleMediaError\)\n/,'']]],
};
const [,,cmd,kind]=process.argv;
if(cmd==='list'){for(const k in M)if(M[k][0]===kind)console.log(k)}
else{const [,f,list]=M[cmd];let s=fs.readFileSync(f,'utf8');const crlf=s.includes('\r\n');s=s.replace(/\r\n/g,'\n');
 for(const [re,to] of list){if(!re.test(s)){console.error('NO MATCH',cmd,re);process.exit(3)}s=s.replace(re,()=>to)}
 fs.writeFileSync(f,crlf?s.replace(/\n/g,'\r\n'):s)}
