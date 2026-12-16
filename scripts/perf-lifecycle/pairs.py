"""Alternate the execution order, retaining complete trial data after every successful run."""
import argparse, json, os, platform, time
from pathlib import Path
from bench import digest, HERE, require, round_trip

def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('before',type=Path)
    p.add_argument('after',type=Path)
    p.add_argument('output',type=Path)
    p.add_argument('--pairs',type=int,default=4)
    p.add_argument('--counts',type=int,nargs='+',default=[1,10,100])
    p.add_argument('--concurrent-logs',type=Path,nargs='+',default=[])
    a=p.parse_args()
    def activity():
        files={}
        for path in a.concurrent_logs:
            if path.exists():
                st=path.stat()
                files[path.name]=dict(bytes=st.st_size,mtime=st.st_mtime)
        return dict(ts=time.time(),load=os.getloadavg(),logs=files)
    require(a.pairs>=1 and len(set(a.counts))==len(a.counts) and min(a.counts)>0,'invalid counts')
    require(not a.output.exists(),'choose a fresh output')
    binaries={'before':a.before.resolve(),'after':a.after.resolve()}
    report=dict(platform=platform.platform(),cpu_count=os.cpu_count(),counts=a.counts,
                fixture_sha=digest(HERE/'codex'),bench_sha=digest(HERE/'bench.py'),
                started=time.time(),pairs=a.pairs,rounds=[],
                binaries={k:dict(binary=v.name,sha256=digest(v)) for k,v in binaries.items()})
    for i in range(a.pairs):
        for key in list(binaries)[::(-1)**i]:
            print(f'Pair {i+1} {key}',flush=True)
            binary=binaries[key]
            start=activity()
            trial=round_trip(binary,a.counts)
            stop=activity()
            require(trial['daemon_exit']==0 and trial['temp_removed'],'unclean exit')
            require(report['binaries'][key]['sha256']==digest(binary)
                    and report['fixture_sha']==digest(HERE/'codex')
                    and report['bench_sha']==digest(HERE/'bench.py'),'inputs changed')
            report['rounds'].append(dict(pair=i+1,version=key,trial=trial,activity=[start,stop]))
            report['updated']=time.time()
            tmp=a.output.with_suffix('.writing')
            tmp.write_text(json.dumps(report,indent=2)+'\n')
            tmp.replace(a.output)

if __name__=='__main__':
    main()
