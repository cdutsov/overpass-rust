[out:csv(::id,::version,name)];
node(id:4759902921,990000000001,49939552)->.a;
node(id:4759902921,990000000001)->.b;
retro("2026-01-15T00:00:00Z")
{
  node.a.b;
  out meta;
  node.a(id:4759902921);
  out meta;
}
