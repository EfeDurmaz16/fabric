"""Single-host, single-daemon Fabric lifecycle benchmark with an offline fixture."""
import datetime, hashlib, json, math, os, re, resource, selectors, signal
import statistics, subprocess as sp, tempfile, time
from pathlib import Path

HERE = Path(__file__).resolve().parent
mono = time.monotonic_ns

def ms(start):
    return round((mono()-start)/1e6, 3)

def wall():
    return time.time_ns() // 1_000_000

def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()

def require(condition, message):
    if not condition:
        raise ValueError(message)

def dist(xs):
    x = sorted(xs)
    return dict(n=len(x), min=x[0], p50=statistics.median(x), p95=x[math.ceil(.95*len(x))-1], max=x[-1])

def timeline(path):
    events={}
    for line in path.read_text().splitlines():
        line=re.sub(r'\x1b\[[0-9;]*m','',line)
        if 'fabricd::dispatch: launched ' in line or 'fabricd::dispatch: placed ' in line or 'managed runner phase ' in line:
            ts=datetime.datetime.fromisoformat(line.split()[0].replace('Z','+00:00')).timestamp()
            fields=dict(re.findall(r'(\w+)="?([\w]+)',line))
            event=events.setdefault(fields['job'],{})
            if 'launch_rpc_us' in fields:
                require('launch_ack_ms' not in event,'duplicate launch')
                event.update(launch_ack_ms=round(ts*1000,3),planning_us=int(fields['planning_us']),
                             launch_rpc_us=int(fields['launch_rpc_us']),ack_attempt=fields['attempt'])
            elif 'phase' in fields:
                event[fields['phase']+'_us']=int(fields['elapsed_us'])
            else:
                event['placed_ms']=round(ts*1000,3)
    return events

def batch(cli, home, node, count):
    goals = [f'fixture-{count:03}-{i:03}' for i in range(count)]
    args = ['run','--repo',home/'src','--include','input.txt','--operation-key',f'run-{count}']
    for goal in goals:
        args += ['--goal',goal]
    probes = home/'probes'
    def probe_count():
        return len(probes.read_text().splitlines()) if probes.exists() else 0
    p0 = probe_count()
    load = os.getloadavg()
    t = mono()
    submit = wall()
    adm = cli(*args)
    admission_ms = ms(t)
    result = cli('ps',adm['batch'],'--watch')
    observed_ms = ms(t)
    p1 = probe_count()
    jobs = adm['jobs']
    require(len(jobs) == len(set(jobs)) == count and result['jobs']==jobs, 'job count or order')
    require(result['succeeded']==count and not result['failed'] and not result['cancelled']
            and len(result['outcomes'])==count, result)
    diff = cli('diff',adm['batch'])
    verified_ms = ms(t)
    require(diff['batch']==adm['batch'] and diff['base']==adm['base']
            and len(diff['alternatives'])==count, 'diff count or base')
    rows = []
    events = timeline(home/'trace')
    for job,goal,out,alt in zip(jobs,goals,result['outcomes'],diff['alternatives']):
        require(out['runner']==node and out['state']=='succeeded' and job==out['job']==alt['job']
                and alt['input']['attempt']==out['attempt'], (job,out,alt))
        change, = alt['changes']
        require(change['path']=='result.txt' and change['before'] is None, change)
        payload = change['edit']['added']
        value,stamp = payload.rstrip('\n').split(':')
        require(value==goal and payload==f'{goal}:{int(stamp)}\n', change)
        info = cli('inspect',job,'--timings')['timings']
        a, = info['attempts']
        require(a['generation']==1 and a['attempt']==out['attempt'] and not info['provider_operations']
                and info['job']==job,info)
        require(submit<=info['created_ms']<=a['granted_ms']<=int(stamp)<=a['ended_ms'], info)
        require(a['request_to_grant_ms'] is not None, info)
        event=events[job]
        require(event['ack_attempt']==a['attempt'] and 'placed_ms' in event,event)
        rows.append(dict(job=job,goal=goal,created_ms=info['created_ms'],fixture_ms=int(stamp),
                         first_activity=out.get('first_activity'),result=alt['input']['result'],**event,**a))
    replay_start = mono()
    require(cli(*args)==adm,'replayed admission mismatch')
    replay_ms = ms(replay_start)
    stats = dict(count=count,load=load,submit_ms=submit,admission_ms=admission_ms,
                 observed_ms=observed_ms,verified_ms=verified_ms,replay_ms=replay_ms,
                 version_probes=p1-p0,batch=adm['batch'],base=adm['base'])
    for key in ('created_ms','granted_ms','placed_ms','launch_ack_ms','first_running_ms','fixture_ms','ended_ms'):
        xs = [round(r[key]-submit,3) for r in rows if r[key] is not None]
        stats[key] = dist(xs) if xs else None
    for key in ('queue_ms','request_to_grant_ms','grant_to_running_ms','running_to_end_ms','planning_us','launch_rpc_us'):
        xs = [r[key] for r in rows if r[key] is not None]
        stats[key] = dist(xs) if xs else None
    print(f"jobs={count} admission={admission_ms} last_end={stats['ended_ms']['max']} verified={verified_ms} probes={p1-p0}",flush=True)
    return dict(stats=stats,rows=rows)

def round_trip(binary, counts):
    require(os.access(HERE / 'codex', os.X_OK), 'compile fixture.c first')
    setup = mono()
    cpu = resource.getrusage(resource.RUSAGE_CHILDREN)
    with tempfile.TemporaryDirectory(dir='/tmp',prefix='fabric-perf-') as temp:
        home = Path(temp)
        (home/'src').mkdir()
        (home/'src/input.txt').write_text('fixture\n')
        (home/'bin').mkdir()
        (home/'bin/codex').symlink_to(HERE/'codex')
        env = dict(HOME=temp,FABRIC_HOME=str(home/'state'),PATH=str(home/'bin')+':/usr/bin:/bin')
        def cli(*args):
            r = sp.run([binary,'--json',*args],cwd=home,env=env,text=True,capture_output=True,timeout=300)
            if r.returncode:
                raise RuntimeError((args[0],r.returncode,r.stderr[-1500:],r.stdout[-1500:]))
            return json.loads(r.stdout)
        with (home/'trace').open('w') as trace, sp.Popen(
                [binary,'--json','serve','--listen','127.0.0.1:0','--wire','tcp-tls'],
                cwd=home,env=dict(env,FABRIC_LOG='info'),text=True,
                stdout=sp.PIPE,stderr=trace,start_new_session=True) as p:
            try:
                with selectors.DefaultSelector() as selector:
                    selector.register(p.stdout, selectors.EVENT_READ)
                    require(selector.select(15),'daemon startup timeout')
                doc = json.loads(p.stdout.readline())['node']
                require(doc['listen'].startswith('127.0.0.1:'),doc)
                ready_ms = ms(setup)
                batches = [batch(cli,home,doc['node'],n) for n in counts]
                require(len(cli('ps')['jobs'])==sum(counts),'unexpected jobs after replay')
                require((home/'src/input.txt').read_bytes()==b'fixture\n' and len(list((home/'src').iterdir()))==1,'source mutated')
            finally:
                cleanup = mono()
                if p.poll() is None:
                    os.killpg(p.pid,signal.SIGTERM)
                    try:
                        p.wait(timeout=5)
                    except sp.TimeoutExpired:
                        os.killpg(p.pid,signal.SIGKILL)
                        p.wait()
                        raise
    cleanup_ms = ms(cleanup)
    require(not home.exists(),'temporary home survived')
    end = resource.getrusage(resource.RUSAGE_CHILDREN)
    return dict(ready_ms=ready_ms,cleanup_ms=cleanup_ms,batches=batches,
                total_user_s=end.ru_utime-cpu.ru_utime,total_sys_s=end.ru_stime-cpu.ru_stime,
                temp_removed=True,daemon_exit=p.returncode)
