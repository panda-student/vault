import {spawn} from 'node:child_process';
import {once} from 'node:events';
import {mkdtemp,readFile,writeFile,mkdir,realpath} from 'node:fs/promises';
import {tmpdir} from 'node:os';
import {join,resolve} from 'node:path';
import {createHash} from 'node:crypto';
import assert from 'node:assert/strict';
import {Client} from '@modelcontextprotocol/sdk/client/index.js';
import {StdioClientTransport} from '@modelcontextprotocol/sdk/client/stdio.js';
const executable=resolve(process.env.VAULT_EXE||'artifacts/test-build/vault.exe');
const root=await mkdtemp(join(tmpdir(),'vault-next-'));
const data=join(root,'data'),report={passed:false,checks:[],root};
const check=(name,ok)=>{report.checks.push({name,passed:!!ok});assert.ok(ok,name);console.log('PASS',name);};
const client=new Client({name:'next-acceptance',version:'1'});
let transport,desktop,dialogHelper;
const secret='FAKE_NEXT_ACCEPTANCE_ONLY_4821',outputs=[];
async function call(name,args){
 let r;try{r=await client.callTool({name,arguments:args});}catch(e){if(e.code===-32602)return {failed:true,value:{code:'UNKNOWN_TOOL'}};throw e;}outputs.push(JSON.stringify(r));
 const text=r.content?.filter(c=>c.type==='text').map(c=>c.text).join('')||'{}';
 return {failed:!!r.isError,value:JSON.parse(text)};
}
try{
 transport=new StdioClientTransport({command:executable,args:['--mcp','--data-dir',data],stderr:'pipe'});
 await client.connect(transport);transport.stderr?.on('data',b=>outputs.push(String(b)));
 check('mcp-server-name',client.getServerVersion()?.name==='vault');
 const config=await call('get_mcp_config',{});
 const launch=config.value.mcpServers?.vault;
 check('mcp-config-name-and-current-path',!config.failed&&launch&&await realpath(launch.command)===await realpath(executable)&&launch.args[0]==='--mcp'&&launch.args[1]==='--data-dir'&&await realpath(launch.args[2])===await realpath(data));
 const tools=(await client.listTools()).tools;
 check('twelve-default-tools-without-sync-settings-api-execution-or-purge',tools.length===12&&!tools.some(t=>/^(send_request|open_tunnel)$/.test(t.name))&&!tools.some(t=>/^(get_settings|update_settings|sync_now)$|execute_api|trash|purge/.test(t.name)));
 const created=await call('create_entries',{items:[
  {kind:'database',title:'MCP DB UVT',tags:['MCP System','UVT'],database:{databaseType:'Oracle',host:'db-next.invalid',port:'1521',databaseName:'ORCL'},secret},
  {kind:'database',title:'MCP DB Local',database:{databaseType:'Redis',host:'127.0.0.1',port:'6379',databaseName:'0'},secret:''},
  {kind:'api',title:'MCP API',services:[{protocol:'openai',url:'https://one.invalid/v1'},{protocol:'anthropic',url:'https://two.invalid'}],secret}
 ]});
 check('batch-create-database-and-api',!created.failed&&created.value.results.length===3);
 const [db,local,api]=created.value.results;
 const meta=await call('get_entries',{id:db.id});
 check('metadata-shows-tags-database-not-secret',!meta.failed&&meta.value.tags.includes('MCP System')&&meta.value.database.databaseName==='ORCL'&&!('secret' in meta.value)&&!('notes' in meta.value));
 for(const query of ['MCP System','UVT','db-next.invalid']){
  const r=await call('search_entries',{query});check(`search:${query}`,r.value.entries.some(e=>e.id===db.id));
 }
 for(const [field,expected] of [['host','db-next.invalid'],['port','1521'],['database_name','ORCL']]){
  const path=join(root,`${field}.txt`);
  const r=await call('write_credential',{credentialId:db.id,field,target:{type:'file',path}});
  check(`local-field-write:${field}`,!r.failed&&(await readFile(path,'utf8'))===expected);
 }
 const secretFile=await call('write_credential',{credentialId:db.id,field:'secret',target:{type:'file',path:join(root,'secret.txt')}});
 check('secret-never-written-to-file',secretFile.failed&&secretFile.value.code==='SECRET_FILE_WRITE_FORBIDDEN');
 // Any program gets the secret from vault itself; its output comes back masked.
 const echo=[process.execPath,'-e','console.log(process.env.VAULT_SECRET===process.argv[1]?"same "+process.argv[1]:"differ")'];
 const ran=await call('write_credential',{credentialId:db.id,field:'secret',target:{type:'command',command:[...echo,'{{secret}}'],env:{VAULT_SECRET:'{{credential}}'}}});
 check('command-receives-secret-and-output-is-masked',!ran.failed&&ran.value.status==='command_finished'&&ran.value.exitCode===0&&ran.value.stdout.trim()==='same ***'&&!JSON.stringify(ran.value).includes(secret));
 const stdin=await call('write_credential',{credentialId:db.id,field:'secret',target:{type:'command',command:[process.execPath,'-e','process.stdin.pipe(process.stdout)'],stdin:'in={{password}}'}});
 check('command-stdin-masked',!stdin.failed&&stdin.value.stdout==='in=***');
 const poisoned=await call('update_entries',{id:db.id,expectedRevision:1,tags:[secret]});
 check('metadata-update',!poisoned.failed);
 const guarded=await call('get_entries',{id:db.id});
 check('new-fields-filter-protected-values',guarded.value.tags.some(t=>t===null));
 const oracle=await call('search_entries',{query:secret});
 check('redacted-fields-not-search-oracle',oracle.value.entries.length===0);
 const bad=await call('delete_entries',{items:[{id:db.id,expectedRevision:2},{id:api.id,expectedRevision:999}]});
 check('batch-delete-rollback',bad.failed&&!(await call('get_entries',{id:db.id})).failed);
 const removed=await call('delete_entries',{id:db.id,expectedRevision:2});
 check('soft-delete',!removed.failed&&(await call('get_entries',{id:db.id})).failed);
 check('deleted-write-blocked',(await call('write_credential',{credentialId:db.id,field:'secret',target:{type:'file',path:join(root,'deleted.txt')}})).failed);
 check('purge-tool-unavailable',(await call('trash.empty',{})).failed);
 check('removed-api-tool-unavailable',(await call('execute_api_request',{credentialId:api.id,path:'/'})).failed);
 // P1: 校验失败必须携带字段级 details，AI 才能定位字段自纠而不是盲试。
 const detailTarget=(await call('create_entries',{kind:'password',title:'Acceptance Restore',url:'https://acceptance.invalid',tags:['AcceptanceTag'],secret})).value;
 check('metadata-reports-known-site',(await call('get_entries',{id:detailTarget.id})).value.siteMissing===false);
 const mismatch=await call('update_entries',{id:api.id,expectedRevision:api.revision,url:'https://mismatch.invalid',services:[{protocol:'openai',url:'https://one.invalid/v1'}]});
 check('invalid-input-details-name-field',mismatch.failed&&Array.isArray(mismatch.value.details)&&mismatch.value.details.some(d=>d.field==='services'&&typeof d.reason==='string'&&d.reason.length>0));
 // One site holds several credential groups; filling picks a group by id.
 const site=(await call('create_entries',{items:[{kind:'password',url:'https://groups.invalid',groups:[{environment:'生产',account:'prod',password:secret},{environment:'测试',account:'test',token:'FAKE_GROUP_TOKEN_ONLY'}]}]})).value.results[0];
 const siteMeta=(await call('get_entries',{items:[{id:site.id}]})).value.results[0];
 check('groups-metadata-without-secrets',siteMeta.name==='groups.invalid'&&siteMeta.groups.length===2&&siteMeta.groups[0].hasPassword&&siteMeta.groups[1].hasToken&&!JSON.stringify(siteMeta).includes('FAKE_GROUP_TOKEN_ONLY'));
 const ambiguous=await call('write_credential',{credentialId:site.id,field:'token',target:{type:'command',command:[process.execPath,'-e',''],env:{T:'{{token}}'}}});
 check('several-groups-require-group-id',ambiguous.failed&&ambiguous.value.code==='GROUP_REQUIRED');
 const groupPath=join(root,'group-account.txt');
 const groupWrite=await call('write_credential',{credentialId:site.id,groupId:siteMeta.groups[1].id,field:'account',target:{type:'file',path:groupPath}});
 check('group-account-written-locally',!groupWrite.failed&&(await readFile(groupPath,'utf8'))==='test');
 const groupToken=await call('write_credential',{credentialId:site.id,groupId:siteMeta.groups[1].id,field:'token',target:{type:'file',path:join(root,'group-token.txt')}});
 check('group-token-never-written-to-file',groupToken.failed&&groupToken.value.code==='SECRET_FILE_WRITE_FORBIDDEN');
 const groupRun=await call('write_credential',{credentialId:site.id,groupId:siteMeta.groups[1].id,field:'token',target:{type:'command',command:[process.execPath,'-e','console.log(process.env.T==="FAKE_GROUP_TOKEN_ONLY"?"ok "+process.env.T:"wrong")'],env:{T:'{{token}}'}}});
 check('group-token-injected-by-vault-only',!groupRun.failed&&groupRun.value.stdout.trim()==='ok ***'&&!JSON.stringify(groupRun.value).includes('FAKE_GROUP_TOKEN_ONLY'));
 // A handle names one credential in full; metadata lists it, so a command needs no credentialId and mixes entries.
 const apiMeta=(await call('get_entries',{id:api.id})).value;
 const tokenOf=meta=>meta.groups.find(g=>g.hasToken).handles.token;
 check('metadata-lists-handles-per-group',tokenOf(apiMeta)===`{{vault:${api.id}.${apiMeta.groups.find(g=>g.hasToken).id}.token}}`&&siteMeta.groups[1].handles.token===`{{vault:${site.id}.${siteMeta.groups[1].id}.token}}`&&siteMeta.groups[0].handles.password===`{{vault:${site.id}.${siteMeta.groups[0].id}.password}}`&&siteMeta.groups[0].handles.token===undefined&&typeof siteMeta.groups[1].handles.basic==='string');
 const compare=[process.execPath,'-e','console.log(process.env.A===process.argv[1]?"same":"differ")'];
 const asApi=await call('write_credential',{credentialId:api.id,field:'secret',target:{type:'command',command:[...compare,'{{secret}}'],env:{A:tokenOf(apiMeta)}}});
 check('handle-resolves-the-same-value-as-the-short-name',!asApi.failed&&asApi.value.stdout.trim()==='same');
 const asSite=await call('write_credential',{credentialId:site.id,groupId:siteMeta.groups[1].id,field:'token',target:{type:'command',command:[...compare,'{{token}}'],env:{A:siteMeta.groups[1].handles.token}}});
 check('handle-names-its-own-group',!asSite.failed&&asSite.value.stdout.trim()==='same');
 const mixed=await call('write_credential',{target:{type:'command',command:[process.execPath,'-e','const a=process.env.A,b=process.env.B;console.log(a&&b&&a!==b?"two-distinct-values":"unexpected")'],env:{A:tokenOf(apiMeta),B:siteMeta.groups[1].handles.token}}});
 check('command-mixes-handles-of-several-entries',!mixed.failed&&mixed.value.stdout.trim()==='two-distinct-values'&&!JSON.stringify(mixed.value).includes('FAKE_GROUP_TOKEN_ONLY'));
 const noCredential=await call('write_credential',{target:{type:'command',command:[process.execPath,'-e','']}});
 check('command-needs-a-credential-entry-or-a-handle',noCredential.failed&&noCredential.value.code==='INVALID_INPUT'&&noCredential.value.details?.some(d=>d.field==='command'));
 const bare=await call('write_credential',{target:{type:'command',command:[process.execPath,'-e',''],env:{T:'{{password}}',U:tokenOf(apiMeta)}}});
 check('short-placeholder-needs-the-credential-entry',bare.failed&&bare.value.code==='INVALID_INPUT'&&bare.value.details?.some(d=>d.field==='placeholder'));
 // One spelling for every target: auto and file take the same handle as value; entry fields have no group.
 const localMeta=(await call('get_entries',{id:local.id})).value;
 const valuePath=join(root,'value-account.txt');
 const byValue=await call('write_credential',{value:siteMeta.groups[1].handles.account,target:{type:'file',path:valuePath}});
 check('value-handle-writes-a-non-secret-field',!byValue.failed&&(await readFile(valuePath,'utf8'))==='test');
 for(const [field,path] of [[siteMeta.groups[1].handles.token,'value-token.txt'],[siteMeta.groups[0].handles.basic,'value-basic.txt']]){
  const secretFile=await call('write_credential',{value:field,target:{type:'file',path:join(root,path)}});
  check(`value-handle-never-writes-a-secret-to-file:${path}`,secretFile.failed&&secretFile.value.code==='SECRET_FILE_WRITE_FORBIDDEN');
 }
 for(const [handle,name,expected] of [[`{{vault:${local.id}.host}}`,'host','127.0.0.1'],[`{{vault:${local.id}.port}}`,'port','6379'],[`{{vault:${local.id}.database_name}}`,'name','0']]){
  const path=join(root,`entry-${name}.txt`);
  const entryField=await call('write_credential',{value:handle,target:{type:'file',path}});
  check(`entry-field-handle-has-no-group:${name}`,!entryField.failed&&(await readFile(path,'utf8'))===expected);
 }
 const basicRun=await call('write_credential',{target:{type:'command',command:[process.execPath,'-e','console.log(process.env.A===Buffer.from("prod:"+process.argv[1]).toString("base64")?"same":"differ")',siteMeta.groups[0].handles.password],env:{A:siteMeta.groups[0].handles.basic}}});
 check('basic-handle-is-the-base64-of-account-and-secret',!basicRun.failed&&basicRun.value.stdout.trim()==='same');
 const service=apiMeta.services.at(-1);
 const serviceRun=await call('write_credential',{target:{type:'command',command:[process.execPath,'-e','console.log(process.env.A)'],env:{A:`{{vault:${api.id}.${service.id}.service_url}}`}}});
 check('service-url-handle-names-an-api-address',!serviceRun.failed&&serviceRun.value.stdout.trim()===service.url);
 const anyService=await call('write_credential',{target:{type:'command',command:[process.execPath,'-e',''],env:{A:`{{vault:${api.id}.service_url}}`}}});
 check('service-url-handle-needs-the-address-when-there-are-several',apiMeta.services.length>1&&anyService.failed&&anyService.value.code==='SERVICE_REQUIRED');
 const both=await call('write_credential',{value:siteMeta.groups[1].handles.token,credentialId:site.id,field:'token',target:{type:'file',path:join(root,'both.txt')}});
 check('value-and-reference-are-never-mixed',both.failed&&both.value.code==='INVALID_INPUT'&&both.value.details?.some(d=>d.field==='value'));
 const groupless=await call('write_credential',{value:`{{vault:${site.id}.password}}`,target:{type:'file',path:join(root,'groupless.txt')}});
 check('a-groups-field-is-not-named-without-its-group',groupless.failed&&groupless.value.code==='INVALID_INPUT'&&groupless.value.details?.some(d=>d.field==='value'));
 for(const [type,target] of [['browser',{port:9222,selector:'input[type=password]'}],['input',{targetId:'unused'}]]){
  const old=await call('write_credential',{value:siteMeta.groups[1].handles.token,target:{type,...target}});
  check(`old-${type}-target-is-refused`,old.failed&&old.value.code==='INVALID_INPUT');
 }
 const captured=await call('write_credential',{value:siteMeta.groups[1].handles.token,target:{type:'auto',targetId:'invalid'}});
 check('auto-with-a-captured-target-refuses-an-unknown-target',!captured.failed&&captured.value.status==='target_unavailable');
 // Encoding slips a model commonly makes are repaired instead of rejected.
 const slipped=await call('update_entries',{items:JSON.stringify([{id:site.id,expectedRevision:String(siteMeta.revision),title:null,groups:{id:siteMeta.groups[0].id,environment:'正式'}}])});
 check('stringified-and-null-arguments-repaired',!slipped.failed);
 // P2: MCP 恢复垃圾桶条目（更新权限范围内），输出保持受控元数据（无备注、无密钥）。
 check('delete-for-restore-cycle',!(await call('delete_entries',{id:detailTarget.id,expectedRevision:detailTarget.revision})).failed);
 const restored=await call('restore_entries',{id:detailTarget.id,expectedRevision:detailTarget.revision});
 check('mcp-restore-returns-controlled-metadata',!restored.failed&&restored.value.id===detailTarget.id&&!('notes' in restored.value)&&!('secret' in restored.value));
 const pinned=await call('pin_entries',{id:detailTarget.id,expectedRevision:restored.value.revision,pinned:true});
 check('mcp-pin-returns-controlled-metadata',!pinned.failed&&pinned.value.pinned===true&&pinned.value.revision===restored.value.revision+1);
 // P2: 全局标签重命名与删除；标签无权限规则时不构成提权，应放行并全局生效。
 check('mcp-organize-rename',!(await call('organize',{kind:'tag',name:'AcceptanceTagRenamed',previous:'AcceptanceTag'})).failed);
 check('organize-rename-applies-globally',(await call('get_entries',{id:detailTarget.id})).value.tags.includes('AcceptanceTagRenamed'));
 check('mcp-organize-delete',!(await call('organize',{kind:'tag',name:'',previous:'AcceptanceTagRenamed'})).failed);
 check('organize-delete-clears-tag',(await call('get_entries',{id:detailTarget.id})).value.tags.length===0);
 const beforeEmptyTagDelete=(await call('get_entries',{id:detailTarget.id})).value;
 check('mcp-create-unused-tag',!(await call('organize',{kind:'tag',name:'UnusedCatalogTag'})).failed);
 check('mcp-delete-unused-tag-directly',!(await call('organize',{kind:'tag',name:'',previous:'UnusedCatalogTag'})).failed);
 const afterEmptyTagDelete=(await call('get_entries',{id:detailTarget.id})).value;
 check('unused-tag-delete-preserves-entry',JSON.stringify(beforeEmptyTagDelete)===JSON.stringify(afterEmptyTagDelete));
 const missingTag=await call('organize',{kind:'tag',name:'',previous:'UnusedCatalogTag'});
 check('deleted-tag-is-not-found',missingTag.failed&&missingTag.value.code==='NOT_FOUND');
 check('all-ai-output-excludes-original-and-base64',outputs.every(o=>!o.includes(secret)&&!o.includes(Buffer.from(secret).toString('base64'))));
 await client.close();
 if(process.env.VAULT_MCP_ONLY!=='1'){
 // Isolated desktop fixture: no real data, no display of protected values in reports.
 const smokePath=join(root,'desktop-smoke.json');
 desktop=spawn(executable,['--data-dir',join(root,'desktop-data'),'--smoke-test',smokePath],{windowsHide:true,stdio:'ignore'});
 const dialogReport=join(root,'native-trash.json');
 dialogHelper=spawn('powershell',['-NoProfile','-ExecutionPolicy','Bypass','-File',resolve('scripts/verify-native-trash.ps1'),'-ProcessId',String(desktop.pid),'-ReportPath',dialogReport],{windowsHide:true,stdio:'ignore'});
 const closed=await Promise.race([once(desktop,'exit'),new Promise(r=>setTimeout(()=>r(null),240000).unref())]);
 if(!closed){desktop.kill();throw Error('Desktop test timeout');}
 const smoke=await readFile(smokePath,'utf8').catch(()=>null);if(!smoke)throw Error(`Desktop exited with code ${closed[0]} without a smoke report`);report.desktop=JSON.parse(smoke);
 check('native-desktop-suite',closed[0]===0&&report.desktop.passed);
 // The helper writes its report after the last click, which can be after the desktop exits.
 if(dialogHelper.exitCode===null&&dialogHelper.signalCode===null)await Promise.race([once(dialogHelper,'exit'),new Promise(r=>setTimeout(r,30000).unref())]);
 report.nativeTrash=JSON.parse((await readFile(dialogReport,'utf8')).replace(/^\uFEFF/,''));check('native-human-confirmation-cancel-and-confirm',report.nativeTrash.passed);
 }else{report.desktopSkipped=true;}
 report.executableSha256=createHash('sha256').update(await readFile(executable)).digest('hex');
 report.passed=true;
}catch(e){report.error=String(e);process.exitCode=1;console.error(report.error);}
finally{try{await client.close();}catch{}await mkdir('docs/evidence',{recursive:true});await writeFile('docs/evidence/next-verification.json',JSON.stringify(report,null,2));}
