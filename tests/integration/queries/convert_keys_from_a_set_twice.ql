[out:csv(::type,amenity,wheelchair,name;false)];
node[amenity=cinema]->.c;
node(id:1372827089,7777378929);
convert x c::=c.set(::),name="fixed",!wheelchair;out;
