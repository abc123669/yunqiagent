"""Fixed replay proxy, not a model-quality metric. Input-token units only."""
import random
import json
import sys

def replay(hi,lo):
    gen=random.Random(20261225)
    calls=lost=queries=cost=rounds=peak=0
    for size in (8192,24576,120000):
        tail=[]
        for step in range(1200):
            fixed=2600+gen.randrange(70,600)
            new=gen.choice([30,60,180,300,420,960,1700])
            horizon=gen.choice([2,4,6,8,12,18,24])
            if fixed+sum(tail)+new>size*hi/100:
                calls+=1
                cost+=sum(tail)
                while len(tail)>4 and fixed+sum(tail)+new+450>size*lo/100:
                    tail.pop(0)
            if step>=24:
                queries+=1
                lost+=len(tail)<horizon
            tail.append(new)
            cost+=sum(tail)+fixed
            peak=max(peak,(sum(tail)+fixed)/size)
            rounds+=1
    return {"high":hi,"low":lo,"turns":rounds,"compressions":calls,"short_reference_retained":round(1-lost/queries,4),"mean_estimated_input":int(cost/rounds),"peak_ratio":round(peak,3)}

if __name__=="__main__":
    print(json.dumps([replay(*p) for p in [(65,45),(76,50),(82,58),(88,65),(92,80)]],indent=2))
