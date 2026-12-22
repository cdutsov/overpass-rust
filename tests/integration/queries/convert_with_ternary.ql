[out:csv(::id,state;false)];node[amenity=cafe];convert x ::id=id(),state=is_tag("opening_hours")?"known":"unknown";out;
