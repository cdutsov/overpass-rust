[out:csv(a,n;false)];
node[amenity=pharmacy](47.0,9.4,47.3,9.7);
convert shop ::=::,::id=id(),side=lat()>47.15;
for->.g(t["side"])
{
  make group a=g.val,n=g.count(deriveds);
  out;
}
