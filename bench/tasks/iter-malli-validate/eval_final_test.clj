(ns malli.experimental.validate-iter-eval-test
  (:require [clojure.test :refer [deftest is testing]]
            [malli.core :as m]
            [malli.error :as me]
            [malli.experimental.validate :as mv]
            [malli.registry :as mr]))

(def opts {:registry (mr/composite-registry (m/default-schemas) (mv/schemas))})

(deftest turn-1-core-validate-and-explain-test
  (let [s (m/schema [:map
                     [:value [:validate (fn [{:keys [a b]}]
                                          (cond-> []
                                            (not= a b) (conj {:in [:a] :type ::mismatch :value a})
                                            (neg? (or b 0)) (conj {:in [:b] :type ::neg :value b})))]]]
                    opts)]
    (is (true? (m/validate s {:value {:a 1 :b 1}})))
    (is (nil? (m/explain s {:value {:a 1 :b 1}})))
    (is (false? (m/validate s {:value {:a 1 :b -2}})))
    (let [ex (m/explain s {:value {:a 1 :b -2}})
          errs (:errors ex)]
      (is (= 2 (count errs)))
      (is (= [:value :a] (:in (first errs))))
      (is (= [:value] (:path (first errs))))
      (is (= ::mismatch (:type (first errs))))
      (is (= 1 (:value (first errs))))
      (is (= [:value :b] (:in (second errs))))
      (is (= ::neg (:type (second errs))))
      (is (= -2 (:value (second errs))))
      (is (= {:value {:a ["mismatch"] :b ["negative"]}}
             (me/humanize ex {:errors (merge me/default-errors
                                             {::mismatch {:error/message "mismatch"}
                                              ::neg {:error/message "negative"}})}))))))

(deftest turn-2-ergonomics-single-map-defaults-boolean-test
  (testing "single error map + defaulted :in, :value, :type"
    (let [s (m/schema [:validate (fn [x] (when (neg? (:a x)) {:in [:a]}))] opts)]
      (is (true? (m/validate s {:a 1})))
      (is (false? (m/validate s {:a -5})))
      (let [err (first (:errors (m/explain s {:a -5})))]
        (is (= [:a] (:in err)))
        (is (= -5 (:value err)))
        (is (= :malli.experimental.validate/invalid (:type err))))))
  (testing "boolean predicate return"
    (let [s (m/schema [:validate (fn [x] (even? x))] opts)]
      (is (true? (m/validate s 4)))
      (is (nil? (m/explain s 4)))
      (is (false? (m/validate s 3)))
      (let [err (first (:errors (m/explain s 3)))]
        (is (= [] (:in err)))
        (is (= 3 (:value err)))
        (is (= :malli.experimental.validate/invalid (:type err)))))))

(deftest turn-3-when-guard-and-warnings-test
  (testing ":when guard skips validator completely when falsey"
    (let [called (atom 0)
          s (m/schema [:validate {:when map?}
                       (fn [x]
                         (swap! called inc)
                         (when-not (:ok x) {:in [:ok] :type ::not-ok}))]
                      opts)]
      (is (true? (m/validate s nil)))
      (is (nil? (m/explain s "not-a-map")))
      (is (= 0 @called))
      (is (false? (m/validate s {:ok false})))
      (is (= 1 @called))))
  (testing ":severity :warning excluded by default, opt-in include-warnings, and warnings helper"
    (let [schema-form [:map
                       [:item [:validate (fn [{:keys [x y]}]
                                           (cond-> []
                                             (> x 10) (conj {:in [:x] :type ::high :value x :severity :warning})
                                             (neg? y) (conj {:in [:y] :type ::neg :value y :severity :error})))]]]
          s (m/schema schema-form opts)]
      (is (true? (m/validate s {:item {:x 20 :y 1}})))
      (is (nil? (m/explain s {:item {:x 20 :y 1}})))
      (let [s-inc (m/schema schema-form (assoc opts :malli.experimental.validate/include-warnings true))
            ex-inc (m/explain s-inc {:item {:x 20 :y 1}})]
        (is (= 1 (count (:errors ex-inc))))
        (is (= [:item :x] (:in (first (:errors ex-inc)))))
        (is (= :warning (:severity (first (:errors ex-inc))))))
      (let [ws (mv/warnings s {:item {:x 20 :y 1}})]
        (is (= 1 (count ws)))
        (is (= [:item :x] (:in (first ws))))
        (is (= :warning (:severity (first ws)))))
      (is (nil? (mv/warnings s {:item {:x 5 :y 1}})))
      (is (false? (m/validate s {:item {:x 20 :y -1}})))
      (is (= 1 (count (:errors (m/explain s {:item {:x 20 :y -1}}))))))))

(deftest turn-4-max-errors-and-schema-fallback-message-test
  (testing ":max-errors truncates after filtering warnings"
    (let [s (m/schema [:validate {:max-errors 2}
                       (fn [_]
                         [{:in [:w] :type ::w :severity :warning}
                          {:in [:a] :type ::e1}
                          {:in [:b] :type ::e2}
                          {:in [:c] :type ::e3}])]
                      opts)
          errs (:errors (m/explain s {:w 0 :a 1 :b 2 :c 3}))]
      (is (= 2 (count errs)))
      (is (= [::e1 ::e2] (mapv :type errs)))))
  (testing "schema-level :error/message and :error/fn fallback in humanize"
    (let [s1 (m/schema [:validate {:error/message "must be even"} even?] opts)
          s2 (m/schema [:validate {:error/fn (fn [{:keys [value]} _] (str "bad:" value))} even?] opts)]
      (is (= ["must be even"] (me/humanize (m/explain s1 3))))
      (is (= ["bad:3"] (me/humanize (m/explain s2 3)))))))
