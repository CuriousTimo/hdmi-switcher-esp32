//! The web pages: static HTML; the script fills them from the API.

pub const INDEX: &str = concat!(
    r#"<!doctype html><html><head><meta charset="utf-8"><title>HDMI Switcher</title>"#,
    r#"<meta name="viewport" content="width=device-width,initial-scale=1">
<style>
body{font-family:system-ui,sans-serif;margin:0 auto;max-width:34rem;padding:1rem;background:#111;color:#eee}
h1{font-size:1.3rem}a{color:#8cf}
button{font:inherit;padding:.6rem .8rem;border-radius:.5rem;border:1px solid #444;background:#222;color:#eee;cursor:pointer}
.ports{display:grid;grid-template-columns:repeat(auto-fill,minmax(9rem,1fr));gap:.5rem}
.ports button{text-align:left}.ports .on{background:#264;border-color:#4a7}
.dot{display:inline-block;width:.6rem;height:.6rem;border-radius:50%;background:#555;margin-right:.4rem}
.dot.live{background:#4c6}.muted{color:#999;font-size:.9rem}.err{color:#f88}
</style></head><body>
<h1>HDMI Switcher</h1>
<p id="status" class="muted">…</p>
<div class="ports" id="ports"></div>
<p><button id="power">Power</button></p>
<p id="msg" class="err"></p>
<p class="muted" id="stats"></p>
<p><a href="/settings">Settings</a></p>
<script>
let st=null;
const $=id=>document.getElementById(id);
function render(s){st=s;
 const on=s.power===true, off=s.power===false;
 let t=off?'Off':(s.port?('Port '+s.port+' · '+s.names[s.port-1]):'Port unknown');
 if(s.origin!=='bus'&&!off)t+=' (not confirmed yet)';
 t+=' · TV '+(s.sink===null?'?':(s.sink?'connected':'not connected'));
 if(!s.bus_active)t='No traffic on the switch bus: is the switch powered?';
 $('status').textContent=t;
 const p=$('ports');p.innerHTML='';
 s.names.forEach((n,i)=>{const b=document.createElement('button');
  const live=s.sources&&s.sources[i];
  b.innerHTML='<span class="dot'+(live?' live':'')+'"></span>'+(i+1)+' · ';
  b.appendChild(document.createTextNode(n));
  if(!off&&s.port===i+1)b.className='on';
  b.onclick=()=>cmd('/api/port',{port:i+1});p.appendChild(b);});
 $('power').textContent=off?'Turn on':(on?'Turn off':'Power on/off');
 $('stats').textContent='bus '+s.stats.tx_per_s+' tx/s · switches '+s.stats.switches+' · drop '+s.stats.drop+' · MQTT '+(s.mqtt?'connected':'not connected');
}
$('power').onclick=()=>cmd('/api/power',st&&st.power===false?{on:true}:(st&&st.power===true?{on:false}:{toggle:true}));
async function cmd(u,b){$('msg').textContent='';
 try{const r=await fetch(u,{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(b)});
  const j=await r.json();if(!j.ok)$('msg').textContent=j.error;}catch(e){$('msg').textContent=String(e);}}
function poll(){fetch('/api/state').then(r=>r.json()).then(render).catch(()=>{});}
function ws(){const w=new WebSocket('ws://'+location.host+'/api/ws');
 w.onmessage=e=>render(JSON.parse(e.data));
 w.onclose=()=>setTimeout(ws,2000);}
poll();ws();setInterval(()=>{if(!st)poll();},3000);
</script></body></html>"#
);

pub const SETTINGS: &str = concat!(
    r#"<!doctype html><html><head><meta charset="utf-8"><title>HDMI Switcher · Settings</title>"#,
    r#"<meta name="viewport" content="width=device-width,initial-scale=1">
<style>
body{font-family:system-ui,sans-serif;margin:0 auto;max-width:34rem;padding:1rem;background:#111;color:#eee}
h1{font-size:1.3rem}h2{font-size:1.05rem;margin-top:1.6rem}a{color:#8cf}
button{font:inherit;padding:.6rem .8rem;border-radius:.5rem;border:1px solid #444;background:#222;color:#eee;cursor:pointer}
label{display:block;margin:.6rem 0 .2rem}input{font:inherit;width:100%;box-sizing:border-box;padding:.4rem;border-radius:.4rem;border:1px solid #444;background:#1b1b1b;color:#eee}
.muted{color:#999;font-size:.9rem}.err{color:#f88}.ok{color:#8f8}
</style></head><body>
<h1>Settings</h1><p><a href="/">← back</a></p>
<form id="f">
<h2>Port names</h2><div id="names"></div>
<h2>MQTT (Home Assistant)</h2>
<label>Server (empty = off)</label><input name="mqtt_host">
<label>Port</label><input name="mqtt_port" type="number" min="1" max="65535">
<label>User</label><input name="mqtt_user" autocomplete="off">
<label>Password <span class="muted" id="mp"></span></label><input name="mqtt_pass" type="password" autocomplete="new-password">
<h2>Wi-Fi</h2>
<label>Network</label><input name="wifi_ssid">
<label>Password <span class="muted" id="wp"></span></label><input name="wifi_pass" type="password" autocomplete="new-password">
<p><button>Save and restart</button> <span id="msg"></span></p>
</form>
<h2>Firmware</h2>
<p class="muted" id="info"></p>
<input type="file" id="bin" accept=".bin"><p><button id="up">Upload and restart</button> <span id="upmsg"></span></p>
<p class="muted">A new build runs on trial: if it does not get back on the network, the board returns to this one.</p>
<script>
const $=id=>document.getElementById(id);const f=$('f');
fetch('/api/settings').then(r=>r.json()).then(s=>{
 ['mqtt_host','mqtt_port','mqtt_user','wifi_ssid'].forEach(k=>f[k].value=s[k]);
 $('mp').textContent=s.mqtt_pass_set?'(set; empty = keep)':'';
 $('wp').textContent=s.wifi_pass_set?'(set; empty = keep)':'';
 s.names.forEach((n,i)=>{const l=document.createElement('label');l.textContent='Port '+(i+1);
  const e=document.createElement('input');e.name='name'+i;e.value=n;$('names').append(l,e);});});
fetch('/api/info').then(r=>r.json()).then(i=>$('info').textContent='Running '+i.firmware+' from '+i.slot+' · up '+i.uptime_s+' s · Wi-Fi '+(i.rssi??'?')+' dBm');
f.onsubmit=async e=>{e.preventDefault();const b={
 mqtt_host:f.mqtt_host.value,mqtt_port:Number(f.mqtt_port.value)||1883,mqtt_user:f.mqtt_user.value,mqtt_pass:f.mqtt_pass.value,
 wifi_ssid:f.wifi_ssid.value,wifi_pass:f.wifi_pass.value,
 names:[0,1,2,3,4,5,6].map(i=>f['name'+i].value)};
 const r=await fetch('/api/settings',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(b)});
 const j=await r.json();$('msg').className=j.ok?'ok':'err';
 $('msg').textContent=j.ok?'Saved: restarting…':j.error;if(j.ok)setTimeout(()=>location.href='/',8000);};
$('up').onclick=()=>{const file=$('bin').files[0];if(!file)return;
 const x=new XMLHttpRequest();x.open('POST','/api/update');
 x.upload.onprogress=e=>$('upmsg').textContent=Math.round(100*e.loaded/e.total)+'%';
 x.onload=()=>{let j={};try{j=JSON.parse(x.responseText)}catch(e){}
  $('upmsg').className=j.ok?'ok':'err';$('upmsg').textContent=j.ok?'Done: restarting…':(j.error||x.status);
  if(j.ok)setTimeout(()=>location.href='/',15000);};
 x.onerror=()=>{$('upmsg').className='err';$('upmsg').textContent='upload failed';};
 x.setRequestHeader('Content-Type','application/octet-stream');x.send(file);};
</script></body></html>"#
);

/// On the setup hotspot.
pub const SETUP: &str = concat!(
    r#"<!doctype html><html><head><meta charset="utf-8"><title>HDMI Switcher · Setup</title>"#,
    r#"<meta name="viewport" content="width=device-width,initial-scale=1">
<style>
body{font-family:system-ui,sans-serif;margin:0 auto;max-width:30rem;padding:1rem;background:#111;color:#eee}
h1{font-size:1.3rem}button{font:inherit;padding:.6rem .8rem;border-radius:.5rem;border:1px solid #444;background:#222;color:#eee}
label{display:block;margin:.6rem 0 .2rem}input{font:inherit;width:100%;box-sizing:border-box;padding:.4rem;border-radius:.4rem;border:1px solid #444;background:#1b1b1b;color:#eee}
.muted{color:#999;font-size:.9rem}.err{color:#f88}.ok{color:#8f8}
</style></head><body>
<h1>HDMI Switcher setup</h1>
<p class="err" id="why"></p>
<form id="f">
<label>Wi-Fi network</label><input name="wifi_ssid" required maxlength="32">
<label>Wi-Fi password</label><input name="wifi_pass" type="password">
<label>MQTT server <span class="muted">(Home Assistant; optional)</span></label><input name="mqtt_host">
<label>MQTT user</label><input name="mqtt_user" autocomplete="off">
<label>MQTT password</label><input name="mqtt_pass" type="password">
<p><button>Save and connect</button></p><p id="msg"></p>
</form>
<p class="muted">Afterwards: <b>http://hdmi-switcher.local</b> on your network. Hold BOOT for 10 s to start over.</p>
<script>
const f=document.getElementById('f'),m=document.getElementById('msg');
fetch('/api/setup-status').then(r=>r.json()).then(s=>{if(s.error)document.getElementById('why').textContent=s.error;
 if(s.wifi_ssid)f.wifi_ssid.value=s.wifi_ssid;}).catch(()=>{});
f.onsubmit=async e=>{e.preventDefault();
 const b={wifi_ssid:f.wifi_ssid.value,wifi_pass:f.wifi_pass.value,mqtt_host:f.mqtt_host.value,mqtt_user:f.mqtt_user.value,mqtt_pass:f.mqtt_pass.value};
 const r=await fetch('/api/settings',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(b)});
 const j=await r.json();m.className=j.ok?'ok':'err';
 m.textContent=j.ok?('Saved. The board now joins '+b.wifi_ssid+'; this hotspot goes away. If it cannot join, the hotspot returns within a minute and a half.'):j.error;};
</script></body></html>"#
);
