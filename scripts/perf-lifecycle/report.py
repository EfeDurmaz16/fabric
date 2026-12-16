"""Validate the local workload and summarize paired trials without mixing sample units."""
import csv, json, statistics, sys
from pathlib import Path
from bench import require, dist

def metrics(trial):
    for key in ('ready_ms','cleanup_ms','total_user_s','total_sys_s'):
        yield ('round',key),trial[key]
    for b in trial['batches']:
        s=b['stats']
        n=s['count']
        for key in ('admission_ms','observed_ms','verified_ms','version_probes','replay_ms'):
            yield (n,key),s[key]
        yield (n,'review_ms'),s['verified_ms']-s['observed_ms']
        yield (n,'end_to_observation_ms'),s['observed_ms']-s['ended_ms']['max']
        yield (n,'load_1m'),s['load'][0]
        for key in ('created_ms','granted_ms','placed_ms','launch_ack_ms','fixture_ms','ended_ms'):
            values=dist([round(row[key]-s['submit_ms'],3) for row in b['rows']])
            require(values==s[key],('timeline mismatch',key))
            for which in ('min','p50','p95','max'):
                yield (n,key+'_'+which),values[which]
        for key in ('queue_ms','request_to_grant_ms','grant_to_running_ms','running_to_end_ms',
                    'planning_us','launch_rpc_us','workspace_restore_us','prepare_us',
                    'harness_spawn_us','harness_adopt_release_us','started_report_us'):
            xs=[r[key] for r in b['rows'] if r.get(key) is not None]
            if len(xs)==n:
                values=dist(xs)
                for which in ('p50','p95'):
                    yield (n,key+'_'+which),values[which]

def validate(data):
    n=data['pairs']
    require(len(data['rounds'])==2*n,'incomplete')
    baseline={}
    for i,r in enumerate(data['rounds']):
        trial=r['trial']
        require(r['pair']==1+i//2 and r['version']==('before','after','after','before')[i%4],'order')
        require(trial['temp_removed'] and trial['daemon_exit']==0,'unclean trial')
        require([b['stats']['count'] for b in trial['batches']]==data['counts'],'counts')
        jobs=set()
        for b in trial['batches']:
            s=b['stats']
            count=s['count']
            require(baseline.setdefault(count,s['batch'])==s['batch'],'mismatched batch')
            require(len(b['rows'])==count,'missing job')
            for ix,row in enumerate(b['rows']):
                require(row['goal']==f'fixture-{count:03}-{ix:03}' and row['job'] not in jobs,'duplicate or wrong goal')
                jobs.add(row['job'])
                require(row['generation']==1 and row['attempt']==row['ack_attempt'] and len(row['result'])==64,'result')
                require(s['submit_ms']<=row['created_ms']<=row['granted_ms']<=row['fixture_ms']<=row['ended_ms'],'time')
    return n

def main():
    data=json.loads(Path(sys.argv[1]).read_text())
    n=validate(data)
    stats={k:[dict(metrics(r['trial'])) for r in data['rounds'] if r['version']==k] for k in ('before','after')}
    w=csv.writer(sys.stdout,lineterminator='\n')
    w.writerow(['jobs','metric','pairs','before_median','after_median','change_pct','paired_median_change_pct',
                'lower_after','before_min','before_max','after_min','after_max'])
    for key in stats['before'][0]:
        if not all(key in t for runs in stats.values() for t in runs):
            print('skipped partial field',key,file=sys.stderr)
            continue
        x,y=([r[key] for r in runs] for runs in stats.values())
        px,py=map(statistics.median,(x,y))
        round3=lambda v:round(v,3)
        w.writerow([*key,n,round3(px),round3(py),round3(100*(py/px-1)) if px else '',
                    round3(statistics.median([100*(b/a-1) for a,b in zip(x,y)])) if all(x) else '',
                    sum(b<a for a,b in zip(x,y)),round3(min(x)),round3(max(x)),round3(min(y)),round3(max(y))])

if __name__=='__main__':
    main()
