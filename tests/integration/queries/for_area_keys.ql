[out:csv(k,n;false)];
area[name="Vaduz"];
for->.g(keys())
{
  make key k=g.val,n=g.count(deriveds);
  out;
}
