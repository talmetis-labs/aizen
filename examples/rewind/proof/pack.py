import pathlib,json,base64,html,os
here=pathlib.Path(__file__).resolve().parent
data=json.loads((here.parent/'report.js').read_text(encoding='utf8').split('=',1)[1].strip().rstrip(';'))
case=data['full']['cases'][0]
assert case['cited'] and case['overlap'] and case['lines']==[5168]
assert data['full']['usage']['prompt_tokens']==3862995
target=pathlib.Path(os.environ.get('CARGO_TARGET_DIR',here/'target'))
wasm=(target/'wasm32-unknown-unknown/release/rewind_proof.wasm').read_bytes()
out=(here/'page.html').read_text(encoding='utf8').replace('RECORD_HERE',json.dumps(case).replace('<',r'\u003c')).replace('BINARY_HERE',base64.b64encode(wasm).decode())
out=out.replace('</html>', '<template id="notices">'+html.escape((here/'NOTICE.txt').read_text(encoding='utf8'))+'</template></html>')
(here.parent/'try.html').write_text(out,encoding='utf8')
