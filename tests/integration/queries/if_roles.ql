[out:csv(::type,::id,name;false)];rel[type=multipolygon](if:count_by_role("outer",ways)>1&&count_distinct_by_role("inner")>0);out;
