"""explain-sql.py <file in crates/paperclip-db/src>...: check the plain SQL texts of a file against all migrations, in memory."""
import os,re,sqlite3,glob,sys
root=os.path.join(os.path.dirname(os.path.abspath(__file__)),'../../crates/paperclip-db/')
db=sqlite3.connect(':memory:'); db.execute('PRAGMA foreign_keys=ON')
for m in sorted(glob.glob(root+'migrations/*.sql')): db.executescript(open(m).read())
for f in sys.argv[1:]:
    s=open(root+'src/'+f).read(); n=0;bad=0
    for lit in re.findall(r'"((?:[^"\\]|\\.)*)"',s,re.S):
        q=re.sub(r'\\\n\s*','',lit).replace('\\"','"')
        if not re.match(r'\s*(SELECT|INSERT|UPDATE|DELETE|WITH)\b',q) or re.search(r'\{\w*\}',q): continue
        k=len(set(re.findall(r'\?(\d+)',q))) or q.count('?')
        try: db.execute('EXPLAIN '+q,[None]*k); n+=1
        except Exception as e: bad+=1; print(f,e,q[:200])
    print(f,'ok',n,'bad',bad)
