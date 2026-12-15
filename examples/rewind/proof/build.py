"""Extract just the Windows browser-routing decision from two public revisions."""
import subprocess as sp, pathlib, sys, os
here=pathlib.Path(__file__).resolve().parent
os.chdir(here)
repo=(pathlib.Path(sys.argv[1]).resolve() if len(sys.argv)>1 else here.parents[2])
old='ea4347394ac83cb7f4017da218cc39a5353c1e9a'
new='82f97e55ff957e7c72adbe3a476fa282e377043b'
def git(*args):
 return sp.check_output(['git','-C',str(repo),*args]).decode().replace('\r\n','\n').rstrip()
def code(rev):
 b=git('show',rev+':src/agent/builtin.rs')
 t=git('show',rev+':src/agent/tools.rs')
 parser=b[b.index('fn browser_open_url('):b.index('fn browser_open_request(')]
 effect=b.split('impl Tool for ShellRun {',1)[1].split('    fn command_to_guard',1)[0].split('    fn workspace_effect(',1)[1]
 effect='    fn workspace_effect('+effect
 enum=t[t.index('pub enum WorkspaceEffect {'):t.index('\n}',t.index('impl WorkspaceEffect {'))+2]
 assert effect.count('std::env::consts::OS')==1
 return '''use serde_json::Value;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
'''+enum+'\n'+parser+'\nstruct ShellRun;\nimpl ShellRun {\n'+effect.replace('std::env::consts::OS','"windows"')+'''}
pub fn classify(cmd: &str) -> u32 {
 let effect = ShellRun.workspace_effect(&serde_json::json!({"command": cmd}));
 assert_eq!(effect.mutates_workspace(), !matches!(effect, WorkspaceEffect::External));
 effect.mutates_workspace() as u32
}'''
assert git('rev-parse',old+':src/agent/builtin.rs')==git('rev-parse',new+'^:src/agent/builtin.rs')
src='#![allow(dead_code)]\nmod old {\n'+code(old)+'\n}\nmod new {\n'+code(new)+'''\n}
static mut INPUT: [u8; 16384] = [0; 16384];
#[no_mangle]
pub extern "C" fn input() -> *mut u8 {std::ptr::addr_of_mut!(INPUT).cast()}
#[no_mangle]
pub extern "C" fn probe(len: usize) -> u32 {
 if len > 16384 {return 4}
 let b=unsafe{std::slice::from_raw_parts(input(),len)};
 let Ok(cmd)=std::str::from_utf8(b) else {return 4};
 old::classify(cmd) | (new::classify(cmd)<<1)
}
#[test]
fn youtube_and_controls(){
 for cmd in ["Start-Process 'https://www.youtube.com'", "powershell.exe -NoProfile -Command \\"Start-Process 'https://www.youtube.com'\\"","start https://www.youtube.com"]{
  assert_eq!((old::classify(cmd),new::classify(cmd)),(1,0));
 }
 for cmd in ["cargo test", "Start-Process 'https://www.youtube.com' -Wait","Start-Process 'https://www.youtube.com' ; cargo test"]{
  assert_eq!((old::classify(cmd),new::classify(cmd)),(1,1));
 }
 let cmd="start \\"\\" \\"https://www.youtube.com\\"";
 assert_eq!((old::classify(cmd),new::classify(cmd)),(0,0));
}
'''
pathlib.Path('router.rs').write_text(src,encoding='utf8')
print('Extracted the two classifiers. Platform pinned to Windows.')
