"""Broad match variant: every fourth line plus its paired reply is erased."""
import sys
from rc3a_scale import bench

if __name__=="__main__":
    assert all(int(n)>0 and int(n)%4==0 for n in sys.argv[3:])
    bench(sys.argv[1],sys.argv[2],sys.argv[3:],wide=True)
